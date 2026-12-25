# Ceri engine

`ceri-engine` is the browser engine behind Ceri. It parses HTML and CSS, runs JavaScript and WebAssembly, lays out and paints pages, and hands finished frames to a host. It is written in Rust and contains no Chromium, WebKit or Servo code and no third-party JavaScript engine.

A host supplies everything outside the page: the window, the network, files and the clipboard. In the default build there is no window and no network client, and the engine never opens a listening socket.

[../docs/frames.md](../docs/frames.md) explains how a frame is made, what is kept between frames, and how to find out where a frame's time goes.

## Features

| Feature | Default | What it adds |
| --- | --- | --- |
| `mimalloc` | yes | mimalloc as the global allocator |
| `webgpu` | yes | the WebGPU API |
| `media` | yes | audio and video |
| `webcodecs` | yes | the WebCodecs API; turns on `media` |
| `windowed` | no | a window host on `winit` and `softbuffer` |
| `native-http` | no | an HTTPS `ResourceProvider` on `ureq`, using the platform's certificate verification |
| `recheck` | no | recomputes every kept layout result and panics on a difference; for tests |

An app can leave out `webgpu`, `media` or `webcodecs` for a smaller executable. Pages then see those globals as missing.

## Running a page

The `ceri-engine` binary loads one page without a window and writes a picture of it. Run it from the repository root:

```powershell
cargo run -p ceri-engine --bin ceri-engine -- --input engine/demo.html --asset-root engine --url https://app.ceri.invalid/ --output target/ceri-engine.bmp --click run-check
```

It prints the navigation result, the layout tree, event results, console output and the number of pixels that differ from the background. The output is BMP or PPM.

These options drive the page before the picture is taken:

- `--width`, `--height` and `--scale` set the viewport and the device pixel ratio.
- `--click ID` clicks an element by its `id`; `--click-at X,Y` and `--move-at X,Y` use coordinates.
- `--text` types into the focused control and `--key` presses a key.
- `--tick MS` advances the page clock.

`--frames`, `--profile` and `--sweep` are for performance work and are described in [frames.md](../docs/frames.md).

### Demos

Each demo is an HTML file in this folder. Put its name after `--input engine/` in the command above, and replace `--click run-check` with the options listed here.

| File | Shows | Options |
| --- | --- | --- |
| `demo.html` | styles, a script and a click | `--click run-check` |
| `flex-demo.html` | flex rows, gaps and alignment | |
| `grid-demo.html` | grid tracks, `repeat()` and gaps | |
| `timer-demo.html` | timers on the page clock | `--tick 16 --tick 84` |
| `dynamic-demo.html` | elements created by script | |
| `selector-demo.html` | selector matching | |
| `collection-demo.html` | arrays and collections | |
| `destructure-demo.html` | destructuring | |
| `defaults-demo.html` | default values in bindings | |
| `computed-key-demo.html` | computed property keys | |
| `iterator-demo.html` | iterators | |
| `event-demo.html` | event dispatch | `--click label` or `--click-at 60,160` |
| `state-demo.html` | `:hover`, `:focus` and `:checked` | `--move-at 80,260 --click switch` |
| `input-demo.html` | typing into a field | `--click name --text rust --key Backspace` |
| `form-demo.html` | form submission | `--click submit` |
| `fetch-demo.html` | `fetch()` of a packaged file | |
| `navigation-demo.html` | links, redirects and history | `--click open-link`, `--click replace-link`, or `--click push-link --click back-link` |
| `url-demo.html` | `URL` and `URLSearchParams` | `--click run-url` |
| `storage-demo.html` | web storage | `--click run-storage` |
| `canvas-demo.html` | 2D canvas | `--click redraw` |
| `image-demo.html` | an SVG image | |
| `module-demo.html` | ES modules | |
| `default-module-demo.html` | default exports | |
| `reexport-demo.html` | named re-exports | |
| `export-star-demo.html` | `export *` | |
| `live-binding-demo.html` | live module bindings | |
| `dynamic-import-demo.html` | `import()` | |
| `json-import-demo.html` | JSON modules | |

### In a window

```powershell
cargo run -p ceri-engine --features windowed --bin ceri-engine-window
```

With `native-http`, the window can load an app from an HTTPS address:

```powershell
cargo run -p ceri-engine --features "windowed native-http" --bin ceri-engine-window -- --native-base https://example.com/app
```

`https://app.ceri.invalid/` is then mapped onto that base. The browser runs on a worker thread, so a slow request does not block the window.

This binary is for trying the engine. Apps use the runtime in the repository root, which adds the platform's dialogs, clipboard and accessibility.

## What is covered

**HTML and DOM.** Parsing with implied elements and end tags, shadow DOM and custom elements, templates, ranges and selection, mutation and resize observers, `<dialog>`, popovers and drag and drop.

**CSS layout.** Block, inline, float, table, flex, grid with subgrid, and multi-column layout, along with positioning, sticky boxes, anchor positioning, container queries, writing modes and scroll snapping.

**CSS styling.** Cascade layers, `@scope`, nesting, `:has()`, custom and registered properties, and the CSS Color 4 and 5 functions. Transforms in 2D and 3D, transitions, keyframe and scroll-driven animations, view transitions, filters, blend modes, masks and clip paths are drawn too. A rule the engine does not understand is dropped and reported to the page console.

**Text.** TrueType, CFF, WOFF and WOFF2 fonts with OpenType shaping, fallback to installed fonts, colour emoji, the Unicode bidirectional and line breaking algorithms, hyphenation at soft hyphens, and every `white-space` mode.

**Forms and editing.** All the standard controls, constraint validation, form reset and submission (URL-encoded and multipart), selection, IME composition and `contenteditable`.

**Images and SVG.** PNG, JPEG, GIF, WebP and SVG, with animated GIF and WebP. SVG has text, gradients, patterns, markers, masks, filters and `<foreignObject>`.

**Canvas and GPU.** A 2D canvas, `OffscreenCanvas`, and WebGL 1 and 2, which draw on the CPU. WebGPU runs on Direct3D 11 on Windows and has a software backend.

**Media.** Audio and video play through decoders the host supplies. The runtime uses Media Foundation on Windows and FFmpeg on Linux. Web Audio, `MediaRecorder` and WebCodecs are included.

**JavaScript.** An interpreter, plus a JIT for x64 Windows and Linux. Modules, generators, async functions, proxies, typed arrays, `Temporal`, and `Intl` with 68 locales. Regular expressions stop with an error after a step limit instead of hanging.

**WebAssembly.** WebAssembly 2.0 with SIMD, shared memory and atomics.

**Networking, storage and workers.** `fetch`, `XMLHttpRequest`, WebSocket and EventSource; streams, including byte streams and compression; cookies, `localStorage`, `sessionStorage`, IndexedDB and `caches`; Web Crypto; dedicated workers.

**Accessibility, printing and devtools.** An accessibility tree, which the runtime passes to UI Automation, AT-SPI2 or NSAccessibility, `window.print()` with tagged PDF output, and a Chrome DevTools Protocol server.

## Embedding

`Browser` holds one page session and `EngineHost` wraps it for a window: it takes input events and returns frames of RGBA pixels. `EngineWorker` runs the same thing on its own thread behind a bounded queue, which drops new input when it is full.

A host gives the page access to the outside through traits passed to `Browser`:

| Trait | Gives the page |
| --- | --- |
| `ResourceProvider` | files and network responses that are not in the packaged bundle |
| `FilePicker` | file names and bytes for file inputs and the File System API |
| `ClipboardProvider` | clipboard contents |
| `ScriptDialogs` | `alert`, `confirm` and `prompt` |
| `MediaDecoder`, `MediaEncoder`, `AudioDevice` | media playback and recording |
| `Microphones` | audio capture |
| `TimeZone` | local time; it is UTC without one |

The page never receives a filesystem path or a native handle. `Browser::with_host_bridge` adds an app's own calls.

`Browser::with_storage_directory` keeps `localStorage`, IndexedDB and `caches` on disk between runs. Without it they last as long as the `Browser`. `sessionStorage` is never written to disk.

When a page fails to load, the engine shows a recovery document. `last_navigation_failure()` on `Browser` or `EngineHost` then returns the URL, the detail and a status: 404 for a missing file, 503 when the provider could not connect, 500 for a parse or script failure, or the upstream status if there was one.

## Tests

```powershell
cargo test --locked -p ceri-engine
```

`tests/wpt_conformance.rs` has more than 400 tests of layout, CSS, SVG and DOM behaviour. They are written for this repository; they are not a web-platform-tests run.

JavaScript is checked against a pinned part of [test262](https://github.com/tc39/test262) at `d53ebc8b`, kept in `conformance/test262`. All 29,512 tests pass. That run is separate because it takes longer:

```powershell
cargo test --release -p ceri-engine --test test262 -- --ignored
```

## What is missing

- The HTML parser does not do foster parenting or the adoption agency algorithm, so content misplaced in a table and misnested formatting tags give a different tree than in other browsers. Markup inside `<title>` and `<textarea>` is parsed as tags. An unterminated tag or comment is an error.
- Customized built-in elements (`is=`) and CSS masonry are not supported.
- COLR version 1 colour fonts are not drawn. Only the first face of a font collection is used, and WOFF2 collections are refused.
- Thai and other scripts that need a dictionary do not break inside words.
- `@font-face` rules that a script adds after navigation are not fetched.
- Arithmetic-coded, lossless and 12-bit JPEG files are refused, as are images over 16,384 pixels on a side or 40 million pixels in all.
- `Temporal` has the ISO and Gregorian calendars only.
- Stored data is not shared between processes.
