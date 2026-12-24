# Guide

Building, packaging and writing apps for ceri, with what the runtime does on failure and what the engine covers. The [README](../README.md) has the overview.

## Build

Install Rust and the native toolchain for the target platform. Nothing else is needed:

```powershell
cargo test --all-targets
cargo test --release -p ceri-engine --test test262 -- --ignored
cargo run --release --bin ceri_bundle -- --output dist\windows-x64
```

The bundler builds whichever app it is pointed at with `--project`, the current directory by default, and reads that app's `ceri.json`:

```json
{
  "identifier": "Ceri",
  "name": "Ceri",
  "binary": "ceri",
  "publisher": "Ceri contributors",
  "icons": ["icons/app.ico", "icons/128x128.png", "web/favicon.svg"],
  "resources": { "web": "assets/web", "sdk": "assets/sdk" },
  "signCommand": ["signtool", "sign", "/fd", "SHA256", "/a", "{file}"]
}
```

Only `identifier` is required. `name` defaults to the Cargo package name, `binary` to its only binary, and `publisher` to its first author. `resources` copies files or directories into the app folder, which is where the runtime looks for its `assets`. `signCommand` runs on each executable the bundle ships, with `{file}` replaced by its path, and on macOS on the `.app` as well.

`"engine"` builds the app without parts of the engine it does not use, for a smaller executable: `"engine": { "webgpu": false, "media": false, "webcodecs": false }`. The parts are `webgpu`, `media` (audio and video elements, Web Audio, media streams and recording), `webcodecs`, which needs `media`, and `mimalloc`, the allocator; a part left out of the entry stays in. Cargo can add to a dependency's features but cannot take its defaults away, so the app's `Cargo.toml` has to depend on ceri with `default-features = false`, and the bundler refuses the entry otherwise. A page that reaches for a part left out finds it missing, as in a browser without it.

The output folder holds `app/`, the executable with its resources, which runs where it is. On Windows it also holds `<name>_<version>_x64-setup.exe`, a per-user installer that needs no administrator rights: it installs to `%LOCALAPPDATA%\Programs\<name>`, adds a Start menu entry and an entry under Installed apps, and takes `/S` to install silently. The uninstaller removes what the runtime registered under the identifier as well: notifications, start at login and URL schemes. On Linux the folder holds `<package>_<version>_amd64.deb`, which installs the app under `/usr/lib/<package>` with a desktop entry and the PNG and SVG icons. On macOS it holds `<name>.app` and `<binary>-<version>.app.tar.gz`, the same bundle packed for download. `codesign` seals the bundle ad hoc, which notifications need and which is enough on the machine that built it; to ship it, set `signCommand` to a `codesign` call with a Developer ID, which then runs on the executable and on the `.app`. Notarize the bundle after that.

Render one frame of the packaged app without opening a window, which is what CI checks on every push:

```powershell
cargo run --bin ceri -- "--ceri-assets=." "--ceri-entry=web/index.html" "--ceri-screenshot=target\app.png"
```

Add `--ceri-scale=1.5` to render at a device pixel ratio other than 1, `--ceri-transparent` to paint the frame over nothing (as a transparent window shows its page, keeping see-through pixels and grayscale glyph antialiasing), `--ceri-sandboxed-renderer` to run rendering in an isolated worker process, and `--ceri-print-pdf=target\out.pdf` (with optional `--ceri-print-landscape` and `--ceri-print-dpi=<dpi>`) to export paginated PDFs.

## Authoring

The web surface is ordinary HTML, CSS and JavaScript. TypeScript projects can consume the declarations in `sdk/index.d.ts` and emit browser-compatible modules into the packaged asset directory.

```js
import { runtimeInfo } from "./sdk/index.js";

const info = await runtimeInfo();
console.log(info.engine, info.recovery);
```

`runtimeInfo()` reads the promise-based `window.ceriQuery` bridge and validates the response shape before returning it.

An app can compile its built pages into its executable instead of shipping an `assets` folder. Its build script names the folder, with `ceri-build` as a build dependency:

```rust
fn main() {
    ceri_build::embed("web/dist");
}
```

and the app hands the files over with `App::new().assets(ceri::embedded_assets!())`. Cargo rebuilds when anything under the folder changes. A `--ceri-assets` folder on the command line still wins over the compiled-in files.

An app ships only the web APIs it uses. `webgpu`, `media` (audio and video elements, Web Audio, media streams and `MediaRecorder`) and `webcodecs` (which needs `media`) are Cargo features of `ceri`, all on by default:

```toml
[dependencies]
ceri = { git = "https://github.com/zeo/ceri", default-features = false, features = ["mimalloc", "media"] }

[profile.release]
codegen-units = 1
lto = "fat"
strip = "symbols"
```

An API left out is missing from pages the way it is in a browser without it: no `navigator.gpu`, a `null` `"webgpu"` context, no `AudioContext`, `HTMLVideoElement` or `VideoDecoder`, and `<video>` and `<audio>` are plain elements. With all three off the Windows executable is 2.8 MB smaller (25.2 MB against 28.0 MB before link-time optimization across crates, which takes off another 0.7 MB). Cargo reads the release profile from the app's own workspace, not from ceri's, so an app repeats the three lines above. `opt-level = "s"` cuts a further fifth of the file and costs up to 70% more time on paint-heavy pages; it suits an app that is mostly forms and text.

The same build script can give a Windows executable its file icon, version details and a Common Controls v6 manifest, written as a resource file the MSVC linker takes directly, so no `rc.exe` is needed:

```rust
ceri_build::resources(ceri_build::Resources {
    icon: Some(std::path::Path::new("icons/icon.ico")),
    company: Some("rot"),
    ..Default::default()
});
```

The product name defaults to the package name, the file description to the product name, and both versions come from the package version. On other targets, and on the GNU toolchain, the call does nothing.

### Commands

An app registers named commands in Rust and grants pages the right to call them. A command takes its arguments and returns its result as serde types; `json_command` and `blocking_json_command` work on the raw call and its JSON text instead:

```rust
use ceri::{App, Capabilities, CommandError, Grant};

#[derive(serde::Deserialize)]
struct Greeting {
    name: String,
}

fn main() -> Result<(), String> {
    App::new()
        .command("greet", |greeting: Greeting| Ok(format!("hello {}", greeting.name)))
        .blocking_json_command("export", |call| {
            std::fs::write("export.json", &call.payload)
                .map(|()| "true".to_string())
                .map_err(|error| CommandError::failed(error.to_string()))
        })
        .capabilities(Capabilities::new(vec![Grant {
            windows: vec!["main".into()],
            origins: vec![ceri::APP_ORIGIN.into()],
            commands: vec!["greet".into(), "export".into()],
        }]))
        .run()
}
```

```js
import { invoke, listen, emit } from "./sdk/index.js";

const reply = await invoke("greet", { name: "ceri" });
const unlisten = await listen("progress", (event) => console.log(event.payload));
await emit("ready", { at: Date.now() });
```

A payload that does not fit the argument type rejects with `invalid-payload`. `command` handlers answer on the engine thread and should return quickly. `blocking_command` handlers each run on a thread of their own, and their promises settle on the next engine frame. Capabilities deny by default: a grant names windows, origins and commands, where each pattern is `*`, an exact name or a prefix ending in `*`. The desktop's own commands are namespaced, such as `dialog:open` or `notification:show`, and only a pattern with a colon reaches them, so `*` grants every app command and none of these. Pages may always drive their window (`window:*`) and read the app version (`app:*`); dialogs, the opener, notifications, autostart, global shortcuts and deep links each need a grant. `microphone:capture` lets `getUserMedia({ audio: true })` record and `enumerateDevices()` list the microphones, on Windows; without it both answer as if the user had refused. A call no grant allows is rejected in the engine before it reaches the app, as a `CeriBridgeError` with code `denied`. An unregistered command rejects with `unknown-command`, a payload that is not JSON serializable with `invalid-payload`, and a handler's own `CommandError` arrives with its code and message. An ArrayBuffer or typed array payload skips JSON: its bytes reach the handler as `call.body`, with `call.payload` set to `null`. A third argument, `invoke(name, bytes, { headers })`, fills `call.headers`, which `call.header(name)` reads without regard to case. `Browser::emit_event` delivers host events to `listen` callbacks as `{ event, payload }`, and `emit` passes page events to the router's `event` hook.

`appWindow` in the SDK drives the page's own window as Tauri's window API does, including `startDragging()` and `startResizeDragging("SouthEast")` from a press handler, and `onCloseRequested(handler)`: while a page listens, the close button, Alt+F4 and `close()` ask its handlers first, and the window closes only when none calls `event.preventDefault()`; `destroy()` closes without asking. `node --test tests/sdk.test.mjs` runs the SDK's tests.

`ceri::command!` builds a `json_command` handler over named arguments, the way a Tauri command takes them. Each argument is read from the page's object under its camelCase name, and an `Option` argument may be left out. The body answers with any serializable value, or with a `Result` whose error is a `CommandError` or a message, which rejects with code `failed`. Naming `call` first also hands the body the call:

```rust
App::new()
    .json_command("star", ceri::command!(|paths: Vec<PathBuf>, on: bool| star(&paths, on)))
    .json_command("owner", ceri::command!(|call| owner(&call.window)))
```

## Failure behavior

Ceri verifies the entry document before the engine starts. Every packaged app document is served from the owned HTTPS origin, through the asset-origin policy behind a `ResourceProvider`. Missing assets, unsafe paths, navigation errors and repeated renderer termination produce a Ceri recovery document with a retry link. The browser's generic network failure page is not part of the application path.

The resolver rejects encoded separators, traversal, malformed UTF-8, Windows device names, invalid path characters, symlink escapes and ambiguous empty path segments. Top-level extensionless routes may use the packaged `index.html`; missing subresources never fall back to the app shell.

Page stylesheets follow CSS error handling. An unsupported rule is dropped and reported to the page console, and the rest of the sheet still applies, so one unknown at-rule cannot blank an app.

See [docs/architecture.md](architecture.md) for the process model and security boundaries.

## Automated runs

An app built with `.devtools(true)` serves the DevTools protocol on `--remote-debugging-port=<port>`. A test drives the page through `Input.dispatchMouseEvent` (including `Alt`/`Ctrl`/`Meta`/`Shift` modifiers), `Input.dispatchTouchEvent`, `Input.dispatchKeyEvent`, `Input.insertText` and `Runtime.evaluate`, emulates devices with `Emulation.setDeviceMetricsOverride`, exports PDFs with `Page.printToPDF`, queries targets and semantics through `Target.*` and `Accessibility.*`, and reads frames with `Page.captureScreenshot`. None of these touch the system's cursor, keyboard or screen.

With `CERI_BACKGROUND=1` in its environment, the app's windows open past the edge of every display. They never take focus or a taskbar button, and they stay off-display through `show`, `setFocus`, maximize, fullscreen, position and drag requests. Their pages run as visible, so timers and animation frames flush without background throttling. The run also leaves the saved window geometry alone. Tests can run this way while the machine is in use.

## The engine

[engine/](../engine/README.md) holds the engine: HTML parsing and a live DOM with Shadow DOM (`::slotted()`, `::part()`, `exportparts`), a CSS cascade with CSS Color 5 (`color-mix()`, OKLCH chroma-reduction gamut mapping, Relative Color Syntax, CSS Values 4 math functions, gradient interpolation spaces, `plus-lighter`), CSS Motion Path (`offset-path`, `offset-distance`, `offset-rotate`, `offset-anchor`, `offset-position`), Individual Transforms (`translate`, `rotate`, `scale`), View Transitions Level 1 (`view-transition-name`, `::view-transition*`, `document.startViewTransition()`, group animation, `:active-view-transition*`), CSS Shapes Level 1 (`shape-outside`, `shape-margin`), HTML5 `<ruby>`/`<rt>`/`<rp>`/`<rb>`/`<rtc>` and vertical writing polish, top-layer `<dialog>`/`[popover]` `::backdrop` and modal inertness, Anchor Positioning Level 1 (`anchor()`, `position-area`, `position-try`, anchor margins), Container Queries Level 3 (`@container style()`, `cq*` units), Selectors Level 4 (`:has()` complex relative selectors with ancestor/sibling invalidation pruning, `:nth-child(An+B of S)`, `:nth-last-child()`, `:user-valid`/`:user-invalid`), `@starting-style` and `transition-behavior: allow-discrete` with `overlay` top-layer exit transitions, `backdrop-filter` and all 16 `mix-blend-mode`s with Backdrop Root and `isolation: isolate`, Multi-Column Layout, `@scope` and `CSSNestedDeclarations`, `@layer`, `@container`, `@page` and `@media print` fragmentation, `@counter-style` and `::marker`, `@property` and `CSS.registerProperty` animated custom properties, CSS Scroll-Driven Animations (`scroll()`, `view()`, named timelines, `animation-range`), logical properties, `writing-mode`, `text-orientation`, UAX 9 paragraph Bidi (`unicode-bidi`, `dir="auto"`, isolates, overrides) with Bidi/Indic caret and selection hit-testing, nested `position: sticky` with multicol `::column` clamping, flex and grid/`subgrid` intrinsic track sizing and baseline propagation, orthogonal flex/grid items, `content-visibility`, empty-block self-collapsing margins, CSS 2.1 `border-collapse` with `<col>`/`<colgroup>` widths, rounded `overflow` clipping on positioned descendants, `text-wrap: balance | pretty`, U+00AD `hyphens`, grapheme/Indic `overflow-wrap: anywhere`, HTML `clip-path` shapes and shorthand/multi-shadow transitions, block, flex, grid and table layout, `transform-style: preserve-3d` depth sorting, positioning, scrolling and clipping, a software paint pass with an sfnt parser, OpenType Indic Devanagari shaping (`deva`/`dev2`, GSUB Type 5/6) with `sfnt_head` glyph cache keying, OpenType GPOS positioning (`SinglePos`, `PairPos`, `MarkBase`, `MarkLig`, `MarkMark`), `font-variant-numeric`, `font-feature-settings`, multi-shadow `text-shadow` lists, and antialiased glyph rasterizer, SVG 2 (`parse_svg` outlined to `1,160 B`, `0` internal `> 16 KiB` functions crate-wide; shapes, `<pattern>`, `<use>`, `<text>`, `<tspan>`, `<marker>`, `<foreignObject>`, `<linearGradient>`, `<radialGradient>`, `<clipPath>`, `<mask>`, `<filter>` with `feColorMatrix`/`feGaussianBlur`/`feDropShadow`/`linearRGB`/`edgeMode` and dashed strokes), a 2D canvas (`createImageBitmap`/`ImageBitmap`/`OffscreenCanvas` `transferToImageBitmap` and worker transferables), WebGL 1 and 2 drawn on the CPU with a GLSL ES 1.00 and 3.00 compiler of its own and 4x multisampling, audio and video through Media Foundation, zero-readback D3D11 NV12 overlays and HDR10 PQ/HLG tone-mapping (`P010` and Linux 10-bit) on Windows and FFmpeg (`libavcodec`/`libswresample`), ALSA (`src/audio.rs` WSL audio clock hardening) and optional VA-API on Linux with host `VideoDecoderQueue`, `AudioDecoderQueue` (AAC/Opus), `VideoEncoderHost` and `AudioEncoderHost` (H.264/AAC/Opus, runtime bitrate reconfiguration), pure-Rust `Mp4Muxer` (`O(1)` `stsc` cursor), `WebmMuxer`, `WavMuxer`, `ContainerDemuxer` (fragmented MP4/`ctts` demuxing + 320-mutation fuzz, midstream resolution switch and WebM VP9/Opus recovery) and HTTP `206 Partial Content` `ProgressiveMediaDemuxer`, and `MediaRecorder` / `MediaRecorderHost`, `MediaCodec::Hevc`/VP9/AV1 probing/seek recovery, the full 11-class WebCodecs JS API (`VideoDecoder`/`AudioDecoder`/`VideoEncoder`/`AudioEncoder`/`ImageDecoder`/`ImageTrackList`/`ImageTrack`/`EncodedVideoChunk`/`EncodedAudioChunk`/`VideoFrame`/`AudioData`, wake/flush ordering across all 4 workers), and WebAudio `BiquadFilter`/`GainStage`/`AnalyserTap`/`StereoPannerNode`/`DelayNode`/`DynamicsCompressorNode`/SPSC `AudioWorkletNode.port`/`ScriptProcessorNode`/partitioned-FFT `ConvolverNode`/oversampled `WaveShaperNode` DSP with JS `AudioParam` automation and audio capture resampling, the full 19-interface `navigator.gpu` WebGPU JS API and `GPUCanvasContext` (`getContext("webgpu")` 3-way exclusion) over `HostGpu` WGSL-to-HLSL 5.0 (recursive-descent `wgsl_validate`, `import_external_texture` via `OpenSharedResource1` + `IDXGIKeyedMutex` zero-copy + BGRA fallback, HDR swapchains, render bundles, async buffer mapping, storage buffer atomics, `textureSampleLevel`, depth-stencil resolve, MRT up to 4 color targets, `depth24plus-stencil8`, `depthBias` (`depthBiasSlopeScale`, `depthBiasClamp`), stencil ops, mipmaps, `texture_2d_array`, `texture_cube`, `3D` textures, `copy_*_ex`, `PipelineStatisticsQuery`, `multi_draw_*_indirect*_count`, and `GPUQuerySet` occlusion and timestamp `ID3D11Query` raw vtable `GetData`) and `SoftwareBackend` (`texture_storage_2d`/`3d`, `var<workgroup>`, `workgroupBarrier()`, indirect draw/dispatch, MSAA 4x resolve across resizes, keyed-mutex D3D11 zero-copy `present_gpu_texture`, `GpuCanvasSurface` swapchain bridge, WARP=SW parity), full JS `WebAssembly` global API (`validate`/`compile`/`instantiate`/`Module`/`Instance`/`Memory`/`Table`/`Global`/errors over Wasm 2.0 Reference Types and 128-bit Fixed-Width SIMD, plus bulk memory including `TableCopy` aliasing handling, multi-value, shared tables/memories/globals, threads (shared memories, the atomic instructions, `memory.atomic.wait`/`notify` across Workers) and deterministic execution fuel), `window.print()` (`beforeprint`/`afterprint`) and end-to-end paged `@page` PDF/UA tagged output with nested heading `/Outlines` through `PdfPrintProvider` and `--ceri-print-pdf`, a multi-realm JavaScript engine (`AbortSignal.any`/`timeout`, JIT pinned `CallIc` + `CALL_IC_SCOPED_JS` + 128-byte `FastFrame` shadow stack, tail-call scope switching, `try_leaf_dom_getter` zero-sync leaf DOM dispatch, natural-run TimSort, branchless `KeyHasher`, GC, parser, bytecode compiler and VM with ES Modules, ES2025 `import-defer`, Import Attributes `json`/`text`/`bytes`, ESM source-phase re-exports + `%AbstractModuleSource%`, full ECMA-262 `CyclicModule` async TLA DFS ordering, top-level `using`/`await using`, `WritableStream`/`TransformStream`/`CompressionStream`/`DecompressionStream`, `URL.canParse`, full HTML Spec `structuredClone` with cycles, DAGs, typed arrays, transfer detaching and `SharedArrayBuffer` rejection, pure-Rust `SubtleCrypto` HMAC/HKDF/PBKDF2/`AES-GCM`/`AES-CBC`/`AES-CTR`/`ECDSA P-256`/`ECDH P-256`/`Ed25519`/`X25519`/`RSA-PSS`/`RSA-OAEP`, `Headers` multi-`Set-Cookie` via `getSetCookie()`, WTF-16 lone-surrogate preservation + `isWellFormed`/`toWellFormed`, `RegExp.escape`, sparse arrays, Stage-3 decorators, RTL RegExp lookbehind, inline/GC/lexer/parser speedups, generators, async functions, promises, workers, fetch, storage, IndexedDB and Web Crypto digests) passing 100.00% of `test262`, platform accessibility adapters with cross-OS ARIA live-region diffs (Windows UIA, Linux AT-SPI2, macOS NSAccessibility and CDP `Accessibility.*`, `Performance.getMetrics`), out-of-process sandboxed renderer isolation (`--ceri-sandboxed-renderer` and `SandboxedRendererPool` per-origin site isolation + cross-origin swap + `CrashBackoffPolicy` + restart-storm bounds + 50-cycle isolation/leak bounds + `RendererPoolTelemetry` + epoch-fenced a11y/GPU/Media/Image/Print IPC, `IpcFrameReader` watchdog timeouts, `SpawnGuard` handshake reap and Windows `SPAWN_INHERIT_LOCK` + `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` pipe-inheritance serialization, `RLIMIT_AS`/Win32 Job Limits OOM recovery, `MemoryPressure` trimming, with Job Objects, Low Integrity and signature mitigations on Windows, `PR_SET_DUMPABLE`, `seccomp-bpf` `EPERM` and user/net/ipc namespaces on Linux, and 17-file trust-boundary hardening), and a platform-neutral frame and input boundary with live `Frame::damage_rects()` routing, waitable DXGI frame latency, DPI/resize blitting, 4-slot Wayland damage ring, `GpuCanvasAlphaMode` (`Opaque` vs `Premultiplied`), native IME composition and `ime_cursor_area` IPC clamping (`AppWindow::create` outlined to `920 B`), Vulkan/EGL/DMA-BUF caps, XDG portal and RFC 2483 drag-drop hardening, AVX2/SSSE3/NEON/SWAR buffer-age dirty-span software packers, and the shared `winit` and `softbuffer` window host.

Host-owned seams keep platform work outside the renderer: `ResourceProvider` for assets and networking, `FilePicker` for file input, `ClipboardProvider` for clipboard text and pasted pictures, `ScriptDialogs` for `alert`, `confirm` and `prompt` (native message boxes and an input dialog in windows, none in captures), `FontSource` for installed faces, and typed `HostRuntimeInfo` for the runtime identity query. The renderer never receives a filesystem path, a native clipboard handle or a socket. The runtime backs the clipboard and file input with the platform clipboard and file dialog.

Links and `window.open` that leave the app origin go to the host instead of navigating the window: the desktop host opens web, mail and phone links in the system's handler, as Tauri's default opener scope allows, and leaves the page where it is. `window.open` returns `null`, as with `noopener`, and an app page opens no second window. A `javascript:` link stays on the page.

A page can fetch outside its own origin only through origins the operator lists, and only over HTTPS. Windows uses the platform HTTP stack, so TLS trust and updates stay with the operating system and the bundle carries no TLS library:

```powershell
ceri.exe --ceri-allow-origin=https://api.example.com
```

Every other origin is refused with a typed rejection the page can catch, and navigation stays on the app origin regardless.

The visual surface covers antialiased outline text with system font fallback, PNG, JPEG and GIF images decoded by the engine itself with natural sizing, `object-fit` and background images, rounded corners, gradients, box shadows, group opacity composited through offscreen layers, 2D and 3D transforms with perspective, generated content through `::before` and `::after`, CSS animations that start when they are applied, and transitions on colors, lengths, shadows, gradients, transforms and every other interpolable property the engine styles, including `transition: all`, timed with real `cubic-bezier()` curves and every `steps()` position, and reported to the page through `transition*` and `animation*` events.

Text fields behave like native fields: a pointer press places the caret, a drag extends the selection, a double click takes the word and a triple click the whole value, Ctrl with an arrow or Backspace moves or deletes by word (Alt on macOS), and Ctrl or Cmd with A, C, X or V selects, copies, cuts and pastes through the host clipboard. The page hears `copy`, `cut` and `paste` first, with a `clipboardData` it can read or fill, and a pasted screenshot arrives there as an image file.

Page text selects the same way outside form fields. A drag can cross paragraphs and inline elements, a double click takes a word, a triple click takes the block, and a drag after a double click grows by whole words. Shift with an arrow, Home or End extends the selection by character, word or line, and Ctrl or Cmd with A selects every rendered line. Copy writes the text as it is drawn, with a line break between blocks, so `<script>` and `<style>` contents never reach the clipboard.

A primary press that moves 4 CSS pixels (3 on macOS) on an element whose `draggable` is true, which by default an image or a link is, fires a cancelable `dragstart` `DragEvent` at that element with the press position, as Blink does. Left uncanceled, the drag runs inside the page: `drag`, `dragenter`, `dragover`, `dragleave`, `drop` and `dragend` fire with a `dataTransfer` that is writable in `dragstart` and readable in `drop`, a text field takes dropped text, and Escape cancels. Nothing leaves the window. On Windows, files dragged in from another program fire the same events at the page and can be dropped on `<input type="file">`; on macOS and Linux only the app hears of them. An app that runs the drag itself, such as an OLE drag of files on Windows, calls it from `WindowControl::run_on_loop`, which runs a task on the thread that owns the native windows.

Scrollbars behave like native scrollbars: the wheel scrolls from anywhere over the gutter, and pressing the thumb drags it with the pointer while it stays grabbed at its press offset.

Beyond the page, an app gets the desktop parts most Tauri apps lean on: windows that can be frameless, transparent, shadowless, click-through, kept out of screen capture or opened without taking focus, and able to remember where they were; a tray icon with check items and submenus; the system's file, folder and message dialogs, with buttons named as the app likes; notifications, start at login, global shortcuts, deep links and a single instance; files dropped on a window; and the Windows high contrast palette, which pages see through `forced-colors`.

### Media on macOS

AVFoundation, VideoToolbox and AudioToolbox decode and encode there, and nothing has to be installed. MP4 and QuickTime files with H.264 or HEVC video, MP3, AAC, FLAC and WAV files, and WebM files with VP9 video and Opus sound play. VP8 and Vorbis have no public decoder on macOS, so a WebM file that uses either fails to load. AV1 is offered only on a Mac that decodes it in hardware.

### Updates

`ceri_bundle --sign-key` writes a `.sig` file beside the setup or package it builds. That file is the update feed: it names the app, the version, the target and the digest of the build, signed with the Ed25519 key. Upload both under a fixed https address and point the app at the `.sig`:

```rust
let updater = Updater::new("Notes", env!("CARGO_PKG_VERSION"), "https://example.com/notes/Notes-setup.exe.sig", PUBLIC_KEY_HEX)?;
if let Some(update) = updater.check()? {
    update.install()?;
}
```

`check` downloads the signature, stops when its version is not newer than the running one (versions are numbers joined by dots), then downloads the build from the same address less `.sig` and keeps it only if the key compiled into the app signed those exact bytes for this app, operating system and architecture. Anything else is an error and nothing is written. It waits on the network, so call it from a `blocking_command` or a thread of the app's own. On Windows `install` runs the setup silently and returns when the files are replaced, so the new version is what starts next; the app chooses whether to restart itself. On Linux and macOS `install` returns an error naming the checked package at `update.path()`: a Linux package needs rights the app does not have, and on macOS the app unpacks the archive over itself or asks the user to.

### Crash reports

An app that panics, on any thread, leaves a text file under its per-user data folder in `crashes`: the version given to `App::version`, the operating system and architecture, the thread, the panic message with its source location, and a backtrace. A panic on the engine thread that the window recovers from is reported the same way. `ceri::crash::reports(identifier)` lists the files earlier runs left, oldest first, and the app reads, sends and deletes them as it sees fit; nothing is uploaded on its own. The newest 20 are kept. A report holds no page address or page content beyond what a panic message itself says. A fault that is not a Rust panic, such as an access violation in native code, leaves no report.

### Menus

Menus are built from the same `MenuItem` the tray uses: items with an id, check items, submenus and separators. `AppHandle::set_menu(window, items, chosen)` gives a window a menu bar under its title bar, replaces the one it has, or removes it when `items` is empty; an app with one menu for every window sets it from `App::on_window_opened`. `AppHandle::popup_menu(window, items, chosen)` opens a menu at the pointer, which is how a context menu is made: the page listens for `contextmenu`, calls `preventDefault()`, and invokes a command of the app's that calls `popup_menu`.

```rust
let events = handle.clone();
handle.set_menu("main", vec![MenuItem::submenu("File", vec![MenuItem::new("open", "Open"), MenuItem::Separator, MenuItem::new("quit", "Quit")])], move |id| events.emit("menu", id))?;
```

`chosen` is called with the item's id on the thread that runs the window loop, so it should hand work off, for instance with `AppHandle::emit`. A check item does not flip by itself here; set the menu again with the new state. Both are native menus on Windows and macOS. On Windows a frameless window has no place for a bar; on macOS the bar is the one at the top of the screen, after the application menu. On Linux they return an error.

### Protocols

`App::protocol` gives the app an origin of its own that a Rust handler answers, for data made on demand or too large to pass through a command: thumbnails, database rows, a file read in ranges.

```rust
App::new().protocol("notes", |request| {
    let body = load_note(request.url()).map_err(|error| error.to_string())?;
    ResourceResponse::new(200, "text/plain", Default::default(), body).map_err(|error| error.to_string())
})
```

The page reaches it at `https://notes.ceri.invalid/`, with `fetch`, `XMLHttpRequest`, or as the source of an image, script or stylesheet. The handler sees the method, headers and body, runs on the engine thread like a `command` handler, and an `Err` reaches the page as a failed request. A name is one lowercase DNS label; `app` and `files` are taken. The app's content security policy applies to these requests as to any other origin, so a policy with `connect-src` or `img-src` has to list the origin. Requests to a protocol never leave the process.

The window takes its caption from `document.title`, its icon from the packaged favicon (or the PNG or SVG an app passes to `App::icon`), and remembers its position and size between launches under the per-user profile. If the engine thread stops, the window restarts it once and then shows the engine's own recovery document.

JavaScript conformance is checked against a pinned `test262` subset in CI (`29,512` passed, `0` failed, `0` skipped of `29,512`; `100.00%`, with all `817` module tests unskipped and `conformance/test262/expected-failures.txt` empty), alongside `313` layout, CSS, SVG and DOM checks in `engine/tests/wpt_conformance.rs`.

[docs/engine-research.md](engine-research.md) carries the candidate comparison and replacement criteria.
