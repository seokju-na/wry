// Copyright 2020-2023 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! Responds to a custom protocol request with a large body read from a reader, which the page reads
//! as a stream. The body is sent as it is read, so the process does not hold it in memory as a
//! whole. Pass the body size in MiB as the first argument (default: 512).

use std::io::Read;

use tao::{
  event::{Event, WindowEvent},
  event_loop::{ControlFlow, EventLoopBuilder},
  window::WindowBuilder,
};
use wry::{
  WebViewBuilder,
  http::{Response, header::*},
};

const PAGE: &str = r#"<!doctype html>
<html>
  <body>
    <pre id="out">reading…</pre>
    <script>
      (async () => {
        const started = performance.now();
        const res = await fetch('/large');
        const reader = res.body.getReader();
        let size = 0;
        let ok = true;
        let parts = 0;
        for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          parts++;
          for (let i = 0; i < value.length; i++) {
            if (value[i] !== (size + i) % 251) ok = false;
          }
          size += value.length;
        }
        const result = { status: res.status, size, parts, ok, ms: Math.round(performance.now() - started) };
        document.getElementById('out').textContent = JSON.stringify(result, null, 2);
        window.ipc.postMessage(JSON.stringify(result));
      })().catch(e => window.ipc.postMessage(JSON.stringify({ error: String(e) })));
    </script>
  </body>
</html>"#;

/// `len` bytes of `i % 251`, generated as they are read.
struct Pattern {
  pos: u64,
  len: u64,
}

impl Read for Pattern {
  fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
    let n = buf.len().min((self.len - self.pos) as usize);
    for (i, b) in buf[..n].iter_mut().enumerate() {
      *b = ((self.pos + i as u64) % 251) as u8;
    }
    self.pos += n as u64;
    Ok(n)
  }
}

fn main() -> wry::Result<()> {
  let len_mib: u64 = std::env::args()
    .nth(1)
    .and_then(|x| x.parse().ok())
    .unwrap_or(512);
  let len = len_mib * 1024 * 1024;

  let event_loop = EventLoopBuilder::new().build();
  let window = WindowBuilder::new().build(&event_loop).unwrap();

  let builder = WebViewBuilder::new()
    .with_asynchronous_custom_protocol("wry".into(), move |_webview_id, request, responder| {
      if request.uri().path() == "/large" {
        let response = Response::builder()
          .header(CONTENT_TYPE, "application/octet-stream")
          .header(CONTENT_LENGTH, len)
          .body(Pattern { pos: 0, len })
          .unwrap();
        responder.respond_with_reader(response);
      } else {
        let response = Response::builder()
          .header(CONTENT_TYPE, "text/html")
          .body(PAGE.as_bytes())
          .unwrap();
        responder.respond(response);
      }
    })
    .with_ipc_handler(|request| println!("{}", request.body()))
    .with_url("wry://localhost");

  #[cfg(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
  ))]
  let _webview = builder.build(&window)?;
  #[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
  )))]
  let _webview = {
    use tao::platform::unix::WindowExtUnix;
    use wry::WebViewBuilderExtUnix;
    let vbox = window.default_vbox().unwrap();
    builder.build_gtk(vbox)?
  };

  event_loop.run(move |event, _, control_flow| {
    *control_flow = ControlFlow::Wait;

    if let Event::WindowEvent {
      event: WindowEvent::CloseRequested,
      ..
    } = event
    {
      *control_flow = ControlFlow::Exit
    }
  });
}
