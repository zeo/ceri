# Browser engine research

Ceri started on CEF, the embedded build of Chromium. On 2026-10-16 it moved to an engine of its own and CEF was removed. This page records why, how the other engines compared, and what any replacement would have to do. The comparison is from October 2026.

What the engine supports today is in [its README](../engine/README.md).

## Why CEF was removed

| The same app, Windows x64 release build | CEF | `ceri-engine` |
| --- | --- | --- |
| Bundle | 411 MB, 252 files | 5.7 MB, 9 files |
| Processes | 6 | 1 |
| Memory | 319.7 MB resident | 28 MB working set |

The app is `web/index.html` at 1120x720. The engine's working set was read four seconds after launch with the animation running. The engine took about 430 ms from process start to a written PNG of the first frame, and a median of 2.7 ms per animating frame over 300 frames. CEF's startup was not measured, so there is no startup comparison.

Keeping CEF as a fallback was possible. It would have meant two engines to patch, two ways to bundle an app and a bridge written twice, and gaps in the new engine would have gone unnoticed whenever the fallback covered for them.

The cost is compatibility. Chromium runs nearly any page, while this engine has missing features and no security history.

## Candidates

| Engine | For | Against | Decision |
| --- | --- | --- | --- |
| CEF | Current web compatibility, process isolation, GPU, media, devtools | Bundle size and the work of following Chromium releases | Removed; its measurements are the baseline |
| Servo | Written in Rust, with a `WebView` API, WebGL, WebGPU and desktop and mobile targets | Sparse embedding documentation, a changing API, GStreamer needed for media, no 1.0 release | Kept for comparison |
| Ladybird | Written from scratch, with no Blink, WebKit or Gecko code | A browser rather than an embeddable library; first alpha planned for 2026 on Linux and macOS | Watched |
| WPE WebKit | Made for embedding, with hardware-accelerated rendering and media | Linux only; WebRTC is off in the official release tarballs | Useful for comparison on Linux |
| Own engine | Control over the whole design, and a small bundle | The size of the job, a long tail of compatibility work, no security history | In use |

Servo's LTS guidance describes the library as best effort, without specific security guarantees. That is fine for an experiment, but it ruled Servo out as the production engine. WebKit has no cross-platform releases: each port publishes its own builds and security advisories.

Servo could still be the better choice for GPU compositing and media, where writing our own costs the most.

## What the app contract hides

Apps do not see which engine they run on. The host needs an engine that can:

- create and destroy a top-level view
- load an application URL from assets the host supplies
- accept input, resize, focus, clipboard and IME events
- report navigation, title, load, console and renderer failure events
- call only the host functions that were registered
- present frames on a surface the platform owns
- end and recover a renderer without changing the app origin
- return typed navigation and recovery errors to the host

The asset resolver, the `https://app.ceri.invalid` origin, the SDK's response shapes, the recovery documents and `ResourceProvider` do not depend on the engine either.

## Requirements for a replacement

A new engine has to do these, in this order.

### Start and load

- start without a loopback listener
- load the exact app origin from packaged assets
- serve modules, styles, JSON, WebAssembly, fonts, images and workers
- return a recovery document owned by the app for missing routes and load failures

### Web platform

- ES modules and same-origin dynamic import
- `fetch`, streams, `URL`, `URLSearchParams` and `AbortController`
- localStorage and Web Crypto digests
- workers, timers, `requestAnimationFrame` and WebAssembly
- CSS grid, flexbox, container queries, forms, focus, selection and IME
- positioned overlays, clipping, scrolling, stacking contexts and z-order
- 2D canvas, WebGL, and WebGPU where the platform has it

### Desktop integration

- audio and video playback
- reporting whether MSE and WebRTC are available
- native clipboard and file picker
- an accessibility tree
- decisions on popups, permissions, fullscreen, downloads and authentication
- crash, reload and recovery

### Platform and security

- Windows, macOS and Linux on x64 first, then ARM64
- a sandbox or equivalent process restrictions
- no renderer access to the asset root except through the host
- reproducible packaging, and a way to ship engine security fixes

Compare engines on the same pages and report passes and failures, startup time, first usable frame, steady memory, crash recovery and bundle size. Speed figures need the workload and both engine versions pinned.

## Sources

- [CEF documentation](https://chromiumembedded.github.io/cef/general_usage.html)
- [Servo project](https://servo.org/)
- [Servo embedding overview](https://book.servo.org/embedding/overview.html)
- [Servo WebView API](https://doc.servo.org/servo/webview/struct.WebView.html)
- [Servo LTS releases](https://book.servo.org/embedding/lts-release.html)
- [Ladybird](https://ladybird.org/)
- [WPE WebKit](https://webkit.org/wpe/)
