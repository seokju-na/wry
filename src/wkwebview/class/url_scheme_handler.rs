// Copyright 2020-2024 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

use std::{
  borrow::Cow,
  ffi::{CStr, CString, c_char},
  panic::AssertUnwindSafe,
  ptr::NonNull,
};

use http::{
  Request, Response as HttpResponse, StatusCode, Version,
  header::{CONTENT_LENGTH, CONTENT_TYPE},
};
use objc2::{
  AllocAnyThread, ClassType, Message,
  rc::Retained,
  runtime::{AnyClass, AnyObject, ClassBuilder, ProtocolObject},
};
use objc2_foundation::{
  NSData, NSError, NSHTTPURLResponse, NSMutableDictionary, NSObject, NSObjectProtocol, NSString,
  NSURL, NSURLErrorCannotDecodeContentData, NSURLErrorDomain, NSUUID,
};
use objc2_web_kit::{WKURLSchemeHandler, WKURLSchemeTask};

use crate::{RequestAsyncResponder, ResponseBody, WryWebView, wkwebview::WEBVIEW_STATE};

pub fn create(name: &str) -> &AnyClass {
  unsafe {
    // Include the address of WEBVIEW_STATE in the class name so that each dylib in the process
    // gets its own ObjC class with method pointers into its own code and data segments.
    let unique_id = std::ptr::addr_of!(WEBVIEW_STATE) as usize;
    let scheme_name = format!("{name}URLSchemeHandler_{unique_id:x}\0");
    let scheme_name = CStr::from_bytes_with_nul(scheme_name.as_bytes()).unwrap();
    let cls = ClassBuilder::new(scheme_name, NSObject::class());
    match cls {
      Some(mut cls) => {
        cls.add_ivar::<*mut c_char>(c"webview_id");
        cls.add_ivar::<usize>(c"protocol_index");
        cls.add_method(
          objc2::sel!(webView:startURLSchemeTask:),
          start_task as extern "C" fn(_, _, _, _),
        );
        cls.add_method(
          objc2::sel!(webView:stopURLSchemeTask:),
          stop_task as extern "C" fn(_, _, _, _),
        );
        cls.add_method(objc2::sel!(dealloc), dealloc as extern "C" fn(_, _));
        cls.register()
      }
      None => AnyClass::get(scheme_name).expect("Failed to get the class definition"),
    }
  }
}

// Task handler for custom protocol
extern "C" fn start_task(
  this: &AnyObject,
  _sel: objc2::runtime::Sel,
  webview: &WryWebView,
  task: &ProtocolObject<dyn WKURLSchemeTask>,
) {
  #[cfg(feature = "tracing")]
  let span =
    tracing::info_span!(parent: None, "wry::custom_protocol::handle", uri = tracing::field::Empty)
      .entered();

  let task_key = task.hash(); // hash by task object address
  let task_uuid = webview.add_custom_task_key(task_key);
  // Dropped on every exit path, including a responder that is never called.
  let task_guard = TaskKeyGuard {
    webview: webview.retain(),
    task_key,
    task_uuid: task_uuid.clone(),
  };

  let ivar = this.class().instance_variable(c"webview_id").unwrap();
  // Owned copy: the handler frees the ivar's string on dealloc, and the responder below may
  // outlive this call.
  let webview_id = unsafe {
    let webview_id_ptr: *mut c_char = *ivar.load(this);
    CStr::from_ptr(webview_id_ptr)
      .to_str()
      .ok()
      .unwrap_or_default()
      .to_owned()
  };

  let ivar = this.class().instance_variable(c"protocol_index").unwrap();
  let protocol_index: usize = unsafe { *ivar.load(this) };

  let function = WEBVIEW_STATE
    .read()
    .unwrap()
    .get(&webview_id)
    .and_then(|v| v.protocol_ptrs.get(protocol_index))
    .cloned();

  if let Some(function) = function {
    // Get url request
    let request = unsafe { task.request() };
    let url = request.URL().unwrap();

    let uri = url.absoluteString().unwrap().to_string();

    #[cfg(feature = "tracing")]
    span.record("uri", uri.clone());

    // Get request method (GET, POST, PUT etc...)
    let method = request.HTTPMethod().unwrap().to_string();

    // Prepare our HttpRequest
    let mut http_request = Request::builder().uri(uri).method(method.as_str());

    // Get body
    let mut sent_form_body = Vec::new();
    let body = request.HTTPBody();
    let body_stream = request.HTTPBodyStream();
    if let Some(body) = body {
      sent_form_body = body.to_vec();
    } else if let Some(body_stream) = body_stream {
      body_stream.open();

      let mut buf = [0u8; 128];
      while body_stream.hasBytesAvailable() {
        let count =
          unsafe { body_stream.read_maxLength(NonNull::new(buf.as_mut_ptr()).unwrap(), buf.len()) };
        sent_form_body.extend_from_slice(&buf[..count as usize]);
      }

      body_stream.close();
    }

    // Extract all headers fields
    let all_headers = request.allHTTPHeaderFields();

    // get all our headers values and inject them in our request
    if let Some(all_headers) = all_headers {
      for current_header in all_headers.allKeys().iter() {
        let header_value = all_headers.valueForKey(&current_header).unwrap();
        // inject the header into the request
        http_request = http_request.header(current_header.to_string(), header_value.to_string());
      }
    }

    let respond_with_404 = || {
      let urlresponse = NSHTTPURLResponse::alloc();
      let response = NSHTTPURLResponse::initWithURL_statusCode_HTTPVersion_headerFields(
        urlresponse,
        &url,
        StatusCode::NOT_FOUND.as_u16().try_into().unwrap(),
        Some(&NSString::from_str(
          format!("{:#?}", Version::HTTP_11).as_str(),
        )),
        None,
      )
      .unwrap();
      unsafe {
        task.didReceiveResponse(&response);
        // Finish
        task.didFinish();
      }
    };

    // send response
    match http_request.body(sent_form_body) {
      Ok(final_request) => {
        let task = task.retain();
        let responder_webview_id = webview_id.clone();
        let responder: Box<dyn FnOnce(HttpResponse<ResponseBody>)> =
          Box::new(move |sent_response| {
            let task = ActiveTask {
              task,
              webview_id: responder_webview_id,
              task_guard,
              url,
            };

            // Perform an upfront validation
            if let Err(_e) = task.validate() {
              #[cfg(feature = "tracing")]
              tracing::warn!("Task invalid before sending response: {:?}", _e);
              return; // If invalid, return early without calling task methods.
            }

            #[cfg(feature = "tracing")]
            let _span = tracing::info_span!("wry::custom_protocol::call_handler").entered();

            let (parts, body) = sent_response.into_parts();
            let result = match body {
              ResponseBody::Bytes(body) => task.respond(&parts, Some(body.len())).and_then(|()| {
                let data = match body {
                  Cow::Owned(content) => NSData::from_vec(content),
                  Cow::Borrowed(content) => NSData::with_bytes(content),
                };
                task.receive_data(&data)?;
                task.finish()
              }),
              ResponseBody::Reader(reader) => task.respond(&parts, None).map(|()| {
                // The body is read off the calling thread, which may be the main thread.
                let task = SendTask(task);
                std::thread::spawn(move || {
                  let task = task.into_inner();
                  if let Err(_e) = task.stream(reader) {
                    #[cfg(feature = "tracing")]
                    tracing::error!("Error streaming the response to the task: {:?}", _e);
                  }
                });
              }),
            };
            if let Err(_e) = result {
              #[cfg(feature = "tracing")]
              tracing::error!("Error responding to task: {:?}", _e);
            }
          });

        #[cfg(feature = "tracing")]
        let _span = tracing::info_span!("wry::custom_protocol::call_handler").entered();

        function(
          &webview_id,
          final_request,
          RequestAsyncResponder { responder },
        );
      }
      Err(_) => respond_with_404(),
    };
  } else {
    #[cfg(feature = "tracing")]
    tracing::warn!(
      "Either WebView or WebContext instance is dropped! This handler shouldn't be called."
    );
  };
}

fn check_webview_id_valid(webview_id: &str) -> crate::Result<()> {
  if !WEBVIEW_STATE.read().unwrap().contains_key(webview_id) {
    return Err(crate::Error::CustomProtocolTaskInvalid);
  }
  Ok(())
}

/// Task may not live longer than async custom protocol handler.
///
/// There are roughly 2 ways to cause segfault:
/// 1. Task has stopped. pointer of the task not valid anymore.
/// 2. Task had stopped, but the pointer of the task has allocated to a new task.
///    Outdated custom handler may call to the new task instance and cause segfault.
fn check_task_is_valid(
  webview: &WryWebView,
  task_key: usize,
  current_uuid: &NSUUID,
) -> crate::Result<()> {
  let latest_task_uuid = webview.get_custom_task_uuid(task_key);
  let Some(latest_uuid) = latest_task_uuid else {
    return Err(crate::Error::CustomProtocolTaskInvalid);
  };
  if &*latest_uuid != current_uuid {
    return Err(crate::Error::CustomProtocolTaskInvalid);
  }
  Ok(())
}

/// Size of the parts a [`ResponseBody::Reader`] body is read and sent to the task in.
const STREAM_PART_SIZE: usize = 256 * 1024;

/// A task the custom protocol handler is responding to. Every call into the task is preceded by a
/// check that the task is still the one the request started, as it may have been stopped.
struct ActiveTask {
  // FIXME: though we give it a static lifetime, it's not guaranteed to be valid.
  task: Retained<ProtocolObject<dyn WKURLSchemeTask>>,
  webview_id: String,
  task_guard: TaskKeyGuard,
  url: Retained<NSURL>,
}

/// Moves an [`ActiveTask`] to the thread that streams its body.
struct SendTask(ActiveTask);

// SAFETY: like `RequestAsyncResponder`, the task is only used by one thread at a time: it is moved
// to the streaming thread after the calling thread is done with it, and `WKURLSchemeTask` may be
// called from any thread.
unsafe impl Send for SendTask {}

impl SendTask {
  fn into_inner(self) -> ActiveTask {
    self.0
  }
}

impl ActiveTask {
  fn validate(&self) -> crate::Result<()> {
    check_webview_id_valid(&self.webview_id)?;
    check_task_is_valid(
      &self.task_guard.webview,
      self.task_guard.task_key,
      &self.task_guard.task_uuid,
    )
  }

  fn call(&self, f: impl FnOnce(&ProtocolObject<dyn WKURLSchemeTask>)) -> crate::Result<()> {
    self.validate()?;
    // Use map_err to convert Option<Retained<Exception>> to crate::Error
    objc2::exception::catch(AssertUnwindSafe(|| f(&self.task)))
      .map_err(|_e| crate::Error::CustomProtocolTaskInvalid)
  }

  /// Sends the status and headers of the response, with a `Content-Length` of `content_len` unless
  /// the headers set one.
  fn respond(
    &self,
    parts: &http::response::Parts,
    content_len: Option<usize>,
  ) -> crate::Result<()> {
    // default: application/octet-stream, but should be provided by the client
    let wanted_mime = parts.headers.get(CONTENT_TYPE);
    // default to 200
    let wanted_status_code = parts.status.as_u16() as i32;
    // default to HTTP/1.1
    let wanted_version = format!("{:#?}", parts.version);

    let headers = NSMutableDictionary::new();
    if let Some(mime) = wanted_mime {
      headers.insert(
        &*NSString::from_str(CONTENT_TYPE.as_str()),
        &*NSString::from_str(mime.to_str().unwrap()),
      );
    }
    if let Some(content_len) = content_len {
      headers.insert(
        &*NSString::from_str(CONTENT_LENGTH.as_str()),
        &*NSString::from_str(&content_len.to_string()),
      );
    }

    // add headers
    for (name, value) in parts.headers.iter() {
      if let Ok(value) = value.to_str() {
        headers.insert(
          &*NSString::from_str(name.as_str()),
          &*NSString::from_str(value),
        );
      }
    }

    let urlresponse = NSHTTPURLResponse::alloc();
    let response = NSHTTPURLResponse::initWithURL_statusCode_HTTPVersion_headerFields(
      urlresponse,
      &self.url,
      wanted_status_code.try_into().unwrap(),
      Some(&NSString::from_str(&wanted_version)),
      Some(&headers),
    )
    .unwrap();

    self.call(|task| unsafe { task.didReceiveResponse(&response) })
  }

  fn receive_data(&self, data: &NSData) -> crate::Result<()> {
    self.call(|task| unsafe { task.didReceiveData(data) })
  }

  fn finish(&self) -> crate::Result<()> {
    self.call(|task| unsafe { task.didFinish() })?;
    // The task key is removed by `TaskKeyGuard`.
    check_webview_id_valid(&self.webview_id)
  }

  /// Sends the body read from `reader` in parts, then finishes the task, or fails it if a read
  /// fails. Stops reading once the task is stopped.
  fn stream(&self, mut reader: Box<dyn std::io::Read + Send>) -> crate::Result<()> {
    let mut buf = vec![0u8; STREAM_PART_SIZE];
    loop {
      match reader.read(&mut buf) {
        Ok(0) => return self.finish(),
        Ok(n) => self.receive_data(&NSData::with_bytes(&buf[..n]))?,
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
        Err(e) => {
          let error = unsafe {
            NSError::errorWithDomain_code_userInfo(
              NSURLErrorDomain,
              NSURLErrorCannotDecodeContentData,
              None,
            )
          };
          self.call(|task| unsafe { task.didFailWithError(&error) })?;
          return Err(crate::Error::Io(e));
        }
      }
    }
  }
}

/// Removes the task key registered by `start_task` once the task is done with, unless the key
/// already belongs to a newer task that reused the same address.
struct TaskKeyGuard {
  webview: Retained<WryWebView>,
  task_key: usize,
  task_uuid: Retained<NSUUID>,
}

impl Drop for TaskKeyGuard {
  fn drop(&mut self) {
    self
      .webview
      .remove_custom_task_key_if_current(self.task_key, &self.task_uuid);
  }
}

extern "C" fn stop_task(
  _this: &ProtocolObject<dyn WKURLSchemeHandler>,
  _sel: objc2::runtime::Sel,
  webview: &WryWebView,
  task: &ProtocolObject<dyn WKURLSchemeTask>,
) {
  webview.remove_custom_task_key(task.hash());
}

extern "C" fn dealloc(this: &AnyObject, _sel: objc2::runtime::Sel) {
  unsafe {
    // Zero-initialized by `new`, so it may be null before `new_ns_view` sets it.
    let ivar = this.class().instance_variable(c"webview_id").unwrap();
    let webview_id: *mut c_char = *ivar.load(this);
    if !webview_id.is_null() {
      drop(CString::from_raw(webview_id));
    }

    let _: () = objc2::msg_send![super(this, NSObject::class()), dealloc];
  }
}
