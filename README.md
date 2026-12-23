<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/banner-dark.png">
    <img src="docs/banner.png" alt="ceri" width="360">
  </picture>
</p>

ceri runs a web app as a desktop app with its own engine inside. There is no Chromium, no WebView2, no WebKit and no Node.js underneath: the engine in [engine/](engine/README.md) is written in Rust against the standard library, JavaScript engine included, and ships with the app.

It is meant to replace Tauri and Electron for apps that want one process, a small download and the same pixels on every machine.

## Numbers

The same small app built three ways, Windows 11 x64 on a Ryzen 7 7800X3D at 1.5x, 2026-12-12: Electron 45.7.0, Tauri 2.13.0 on WebView2 158 and ceri at `b2b37d7`, each at its framework's defaults. [bench/](bench/README.md) holds the three apps and the script, and `pwsh bench\bench.ps1` reruns it.

| | Electron | Tauri (WebView2) | ceri |
| --- | ---: | ---: | ---: |
| Installer | 115.7 MB | 1.4 MB | 12.0 MB |
| Unpacked app on disk | 357.6 MB | 8.8 MB | 26.6 MB |
| On disk with the engine it draws with | 357.6 MB | 543.5 MB | 26.6 MB |
| Start to first paint, warm, median of 10 (min to max) | 532 ms (518 to 542) | 590 ms (548 to 796) | 105 ms (100 to 108) |
| Working set | 297.8 MB | 340.7 MB | 46.3 MB |
| Private bytes | 153.5 MB | 178.9 MB | 28.5 MB |
| Processes | 4 | 7 | 1 |
| CPU over 20 s idle, median of 3 windows (min to max) | 16 ms (16 to 16) | 62 ms (31 to 78) | 0 ms (0 to 0) |

Tauri is the smaller download and the smaller folder because it draws with the WebView2 runtime, which Windows 11 ships and every WebView2 app shares; the third row counts that runtime, 535 MB on disk here, where ceri and Electron carry their engines. Start is a warm one, timed from process creation to the page's own report that the frame holding its rows was drawn, which comes before the pixels reach the glass; the same launch with the file cache emptied needs an elevated run (`-ColdRuns`) and has not been measured. An earlier run of this table had one 20 s window in which ceri used 828 ms; it did not come back in these three windows or in four more minutes of watching the app each second, and its cause is not known.

An app that leaves out WebGPU, media and WebCodecs in its `ceri.json` ships an executable 2.6 MB smaller and an 11.1 MB installer; the [guide](docs/guide.md) has the entry.

All eight screens of clip (a game clip recorder ported from Tauri) match its WebView2 build at 1x, 1.5x and 2x: no more than 0.5% of pixels differ by a CIEDE2000 distance over 2.0. An app needs only the Visual C++ runtime.

## Build

Install Rust and the native toolchain for your platform, then:

```powershell
cargo test --all-targets
cargo run --release --bin ceri_bundle -- --output dist\windows-x64
```

The bundler reads the app's `ceri.json` and writes the app folder plus a per-user Windows installer, a `.deb` on Linux, or a signed `.app` and its archive on macOS. [docs/guide.md](docs/guide.md) covers packaging, embedding assets and icons.

## Writing an app

Pages are plain HTML, CSS and JavaScript. Rust registers commands and grants pages the right to call them; the SDK in `sdk/` calls them the way Tauri's `invoke` does:

```rust
#[derive(serde::Deserialize)]
struct Greeting {
    name: String,
}

ceri::App::new()
    .command("greet", |greeting: Greeting| Ok(format!("hello {}", greeting.name)))
    .run()
```

```js
import { invoke, listen, appWindow } from "./sdk/index.js";

const reply = await invoke("greet", { name: "ceri" });
await appWindow.onCloseRequested((event) => {
  if (hasUnsavedWork()) event.preventDefault();
});
```

Apps also get frameless and transparent windows, a tray, native dialogs, notifications, global shortcuts, deep links, start at login, a single instance, signed updates, crash reports, protocols answered in Rust and, on Windows and macOS, menu bars and context menus. Capabilities deny by default. The [guide](docs/guide.md) has the full command, window and capability reference, and [docs/architecture.md](docs/architecture.md) the process model and security boundaries.

## The engine

HTML and a live DOM with Shadow DOM (`::slotted()`, `::part()`, `exportparts`); CSS Color 5 (`color-mix()`, OKLCH chroma-reduction gamut mapping, Relative Color Syntax, CSS Values 4 math functions, gradient interpolation spaces, `plus-lighter`), CSS Motion Path (`offset-path`, `offset-distance`, `offset-rotate`, `offset-anchor`, `offset-position`), Individual Transforms (`translate`, `rotate`, `scale`), View Transitions Level 1 (`view-transition-name`, `::view-transition*`, `document.startViewTransition()`, group animation, `:active-view-transition*`), CSS Shapes Level 1 (`shape-outside`, `shape-margin`), HTML5 `<ruby>`/`<rt>`/`<rp>`/`<rb>`/`<rtc>` and vertical writing polish, top-layer `<dialog>`/`[popover]` `::backdrop` and modal inertness, Anchor Positioning Level 1 (`anchor()`, `position-area`, `position-try`, anchor margins), Container Queries Level 3 (`@container style()`, `cq*` units), Selectors Level 4 (`:has()` complex relative selectors with ancestor/sibling invalidation pruning, `:nth-child(An+B of S)`, `:nth-last-child()`, `:user-valid`/`:user-invalid`), `@starting-style` and `transition-behavior: allow-discrete` with `overlay` top-layer exit transitions, `backdrop-filter` and `mix-blend-mode` Backdrop Root isolation, `isolation: isolate`, Multi-Column Layout, `@scope` and `CSSNestedDeclarations`, `@page` and `@media print` fragmentation, `@counter-style` and `::marker`, `@property` and `CSS.registerProperty` animated custom properties, CSS Scroll-Driven Animations (`scroll()`, `view()`, named `scroll-timeline`/`view-timeline`/`timeline-scope`, `animation-range`), logical properties, `writing-mode` and `text-orientation`, UAX 9 paragraph Bidi (`unicode-bidi`, `dir="auto"`, isolates, overrides) and Bidi/Indic caret and selection hit-testing, OpenType Indic shaping (Devanagari `deva`/`dev2`, GSUB Type 5/6) and `sfnt_head` glyph cache keying, OpenType GPOS (`SinglePos`, `PairPos`, `MarkBase`, `MarkLig`, `MarkMark`), `font-variant-numeric`, `font-feature-settings`, multi-shadow `text-shadow` lists, `text-wrap: balance | pretty`, U+00AD `hyphens`, grapheme/Indic `overflow-wrap: anywhere`, HTML `clip-path` shapes, empty-block self-collapsing margins, CSS 2.1 `border-collapse` with `<col>`/`<colgroup>` widths, rounded `overflow` clipping on positioned descendants, nested `position: sticky` with multicol `::column` clamping, flex and grid/`subgrid` intrinsic track sizing and baseline propagation, orthogonal flex/grid items, `content-visibility`, tables, 2D and 3D transforms with `transform-style: preserve-3d` depth sorting, animations, and shorthand and multi-shadow transitions; canvas 2D (`createImageBitmap`/`ImageBitmap`/`OffscreenCanvas` `transferToImageBitmap` and worker transferables) and WebGL 1 and 2 with 4x multisampling; SVG 2 shapes (`parse_svg` outlined to `1,160 B`, `0` internal `> 16 KiB` functions crate-wide), `<pattern>`, `<use>`, `<text>`, `<tspan>`, `<marker>`, `<foreignObject>`, gradients, `<clipPath>`, `<mask>`, `<filter>` (`feColorMatrix`/`feGaussianBlur`/`feDropShadow`/`linearRGB`/`edgeMode`), and dashed strokes (`313` WPT conformance checks, `Over16KiB_owned_all: 0` and `Over16KiB_ceri_prod: 0` across all 8 ELFs); PNG, JPEG, GIF and WebP, animated ones included, plus the full 11-class WebCodecs JS API (`VideoDecoder`/`AudioDecoder`/`VideoEncoder`/`AudioEncoder`/`ImageDecoder`/`ImageTrackList`/`ImageTrack`/`EncodedVideoChunk`/`EncodedAudioChunk`/`VideoFrame`/`AudioData`, wake/flush ordering across all 4 workers); audio and video through Media Foundation, zero-readback D3D11 NV12 overlays, HDR10 PQ/HLG tone-mapping (`P010` and Linux 10-bit), FFmpeg (`libavcodec`/`libswresample`), ALSA (`src/audio.rs` WSL audio clock hardening), optional VA-API, `VideoDecoderQueue`, `AudioDecoderQueue`, `VideoEncoderHost`, `AudioEncoderHost` (Windows MF H.264/AAC and Linux FFmpeg H.264/AAC/Opus, runtime bitrate reconfiguration), pure-Rust `Mp4Muxer`, `WebmMuxer`, `WavMuxer`, `ContainerDemuxer` (`O(1)` MP4 `stsc` cursor, fragmented MP4/`ctts` demuxing with 320-mutation fuzz, midstream resolution switch and WebM VP9/Opus recovery) and HTTP `206 Partial Content` `ProgressiveMediaDemuxer`, `MediaRecorder` / `MediaRecorderHost`, WebAudio `BiquadFilter`/`GainStage`/`AnalyserTap`/`StereoPannerNode`/`DelayNode`/`DynamicsCompressorNode`/SPSC `AudioWorkletNode.port`/partitioned-FFT `ConvolverNode`/oversampled `WaveShaperNode` DSP with `AudioParam` automation, and `MediaCodec::Hevc`/VP9/AV1 probing on Windows and Linux; live `Frame::damage_rects()` routing, waitable DXGI frame latency, DPI resize blitting, 4-slot Wayland damage ring, `GpuCanvasAlphaMode` (`Opaque` vs `Premultiplied`), native IME composition and `ime_cursor_area` IPC clamping (`AppWindow::create` outlined to `920 B`), Vulkan/EGL/DMA-BUF and VA-API/ALSA enumeration, XDG portal and RFC 2483 drag-drop hardening, and AVX2/SSSE3/NEON/SWAR buffer-age dirty-span software presentation; full 19-interface `navigator.gpu` WebGPU JS API and `GPUCanvasContext` (`getContext("webgpu")` 3-way exclusion) over `HostGpu` WGSL-to-HLSL 5.0 (recursive-descent `wgsl_validate`, `import_external_texture` via `OpenSharedResource1` + `IDXGIKeyedMutex` zero-copy + BGRA fallback, HDR swapchains, render bundles, async buffer mapping, storage buffer atomics, `textureSampleLevel`, depth-stencil resolve, MRT up to 4 color targets, `depth24plus-stencil8`, `depthBias` (`depthBiasSlopeScale`, `depthBiasClamp`), stencil ops, mipmaps, `texture_2d_array`, `texture_cube`, `3D` textures, `copy_*_ex`, `PipelineStatisticsQuery`, `multi_draw_*_indirect*_count`, and `GPUQuerySet` occlusion and timestamp `ID3D11Query` raw vtable `GetData`) and `SoftwareBackend` (`texture_storage_2d`/`3d`, `var<workgroup>`, `workgroupBarrier()`, indirect draw/dispatch, MSAA 4x resolve across resizes, keyed-mutex D3D11 zero-copy `present_gpu_texture`, `GpuCanvasSurface` swapchain bridge, D3D11 WARP parity); full JS `WebAssembly` global API (`validate`/`compile`/`instantiate`/`Module`/`Instance`/`Memory`/`Table`/`Global`/errors over Wasm 2.0 Reference Types and 128-bit Fixed-Width SIMD, plus bulk memory including `TableCopy` aliasing handling, multi-value, shared tables, memories and globals, threads (shared memories, the atomic instructions, `memory.atomic.wait`/`notify` across Workers), and execution fuel); `window.print()` (`beforeprint`/`afterprint`) and end-to-end paged PDF/UA tagged export with nested heading `/Outlines` (`--ceri-print-pdf`); Windows UIA, Linux AT-SPI2, macOS NSAccessibility with cross-OS ARIA live-region diffs (`UIA`/`AT-SPI2`/`NSAccessibility`), CDP `Accessibility.*`, `Performance.getMetrics`, `Page.printToPDF`, `Input.dispatchTouchEvent`, `Input.dispatchMouseEvent` modifiers, `Emulation.setDeviceMetricsOverride`, and `CERI_BACKGROUND=1` unthrottled `requestAnimationFrame` flushes; sandboxed renderer workers (`--ceri-sandboxed-renderer`, `SandboxedRendererPool` per-origin site isolation + cross-origin swap + `CrashBackoffPolicy` + restart-storm bounds + 50-cycle isolation/leak bounds + `RendererPoolTelemetry` + epoch-fenced a11y/GPU/Media/Image/Print IPC, `IpcFrameReader` watchdog timeouts, `SpawnGuard` handshake reap and Windows `SPAWN_INHERIT_LOCK` + `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` pipe-inheritance serialization, `RLIMIT_AS`/Win32 Job Limits OOM recovery, `MemoryPressure` trimming, Job Objects, restricted tokens and non-Microsoft-binary mitigations on Windows, `seccomp-bpf` and user/net/ipc namespaces on Linux, plus 17-file trust-boundary hardening), reproducible Linux `.deb`, macOS `.app`/`.icns`/`.app.tar.gz`, and hardened Windows `ceri_bundle` (Ed25519 signing, detached `.sig`, `.zip`/`.tar.gz`/`.AppImage` `--normalize` and `--verify` deep payload SHA-256 + SBOM/signature verification, symlink, empty-binary, cap and case-collision checks, `Over16KiB_owned_all: 0` across all 8 ELFs); and a multi-realm JavaScript engine (`AbortSignal.any`/`timeout`, ES Modules with ES2025 `import-defer`, Import Attributes `json`/`text`/`bytes`, ESM source-phase re-exports + `%AbstractModuleSource%`, full ECMA-262 `CyclicModule` async TLA DFS ordering, top-level `using`/`await using`, `WritableStream`/`TransformStream`/`CompressionStream`/`DecompressionStream` with `gzip`/`deflate`/`deflate-raw`, `URL.canParse`, full HTML Spec `structuredClone` with cycles, DAGs, typed arrays, transfer detaching and `SharedArrayBuffer` rejection, pure-Rust `SubtleCrypto` HMAC/HKDF/PBKDF2/`AES-GCM`/`AES-CBC`/`AES-CTR`/`ECDSA P-256`/`ECDH P-256`/`Ed25519`/`X25519`/`RSA-PSS`/`RSA-OAEP`, `Headers` multi-`Set-Cookie` via `getSetCookie()`, WTF-16 lone-surrogate preservation + `isWellFormed`/`toWellFormed`, `RegExp.escape`, JIT pinned `CallIc` + `CALL_IC_SCOPED_JS` + 128-byte `FastFrame` shadow stack, tail-call scope switching and `try_leaf_dom_getter` zero-sync leaf DOM dispatch with `Over16KiB_owned_all: 0` across all 8 ELFs, natural-run TimSort, branchless `KeyHasher`, sparse arrays, Stage-3 decorators, RTL RegExp lookbehind, inline/GC/lexer/parser optimizations, workers, fetch, IndexedDB and Web Crypto digests) passing 100.00% of the pinned `test262` subset (29,512 passed, 0 failed, 0 skipped of 29,512 tests). [engine/README.md](engine/README.md) lists what is covered.

## License

Apache 2.0 or MIT, at your option: [LICENSE-APACHE](LICENSE-APACHE), [LICENSE-MIT](LICENSE-MIT).
