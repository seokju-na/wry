---
"wry": minor
---

Add `RequestAsyncResponder::respond_with_reader` to respond to a custom protocol request with a body read from a reader as it is sent to the webview, so a large body is not held in memory as a whole. The body is streamed on macOS, iOS and Linux, and read into memory before the response is sent on Windows and Android.
