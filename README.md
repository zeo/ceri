<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/banner-dark.png">
    <img src="docs/banner.png" alt="ceri" width="360">
  </picture>
</p>

ceri runs a web app as a desktop app with its own engine inside. There is no Chromium, no WebView2, no WebKit and no Node.js underneath: the engine in [engine/](engine/README.md) is written in Rust against the standard library, JavaScript engine included, and ships with the app.

It is meant to replace Tauri and Electron for apps that want one process, a small download and the same pixels on every machine.

## Numbers

Windows x64, clip (a game clip recorder) as its Tauri release against its ceri port, 2026-11-20, at 1.5x:

| | Tauri on WebView2 | ceri |
| --- | --- | --- |
| Processes | 7 | 1 |
| Working set | 376 MB | 179 MB |
| Private bytes | 296 MB | 216 MB |
| Window asked for to a drawn shell | 787 ms | 565 ms |
| CPU over 20 s idle | 16 ms | 0 ms |
| CPU to play a 6 s clip | 4.69 s | 4.08 s |

All eight of clip's screens match the WebView2 build at 1x, 1.5x and 2x: no more than 0.5% of pixels differ by a CIEDE2000 distance over 2.0. The release `ceri.exe`, engine included, is 17 MB and needs only the Visual C++ runtime.

## Build

Install Rust and the native toolchain for your platform, then:

```powershell
cargo test --all-targets
cargo run --release --bin ceri_bundle -- --output dist\windows-x64
```

The bundler reads the app's `ceri.json` and writes the app folder plus a per-user Windows installer, or a `.deb` on Linux. [docs/guide.md](docs/guide.md) covers packaging, embedding assets and icons.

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

Apps also get frameless and transparent windows, a tray, native dialogs, notifications, global shortcuts, deep links, start at login and a single instance. Capabilities deny by default. The [guide](docs/guide.md) has the full command, window and capability reference, and [docs/architecture.md](docs/architecture.md) the process model and security boundaries.

## The engine

HTML and a live DOM with Shadow DOM (`::slotted()`, `::part()`, `exportparts`); CSS with Anchor Positioning Level 1, all 16 `mix-blend-mode`s and `isolation: isolate`, Multi-Column Layout, `@scope`, `@page` and `@media print` fragmentation, `@counter-style` and `::marker`, logical properties, `writing-mode` and `text-orientation`, UAX 9 paragraph Bidi (`unicode-bidi`, `dir="auto"`, isolates, overrides), OpenType Indic shaping (Devanagari `deva`/`dev2`, GSUB Type 5/6) and `sfnt_head` glyph cache keying, OpenType GPOS (`SinglePos`, `PairPos`, `MarkBase`, `MarkLig`, `MarkMark`), `font-variant-numeric`, `font-feature-settings`, multi-shadow `text-shadow` lists, HTML `clip-path` shapes, empty-block self-collapsing margins, CSS 2.1 `border-collapse` with `<col>`/`<colgroup>` widths, rounded `overflow` clipping on positioned descendants, flex, grid and `subgrid`, `content-visibility`, tables, 2D and 3D transforms, animations, and shorthand and multi-shadow transitions; canvas 2D and WebGL 1 and 2; SVG 2 shapes, `<pattern>`, `<use>`, `<text>`, `<tspan>`, `<marker>`, gradients, `<clipPath>`, `<mask>`, `<filter>`, and dashed strokes (`98` WPT conformance checks); PNG, JPEG, GIF and WebP, animated ones included, plus `HostImageDecoder`; audio and video through Media Foundation, zero-readback D3D11 NV12 overlays, HDR10 PQ/HLG tone-mapping (`P010` and Linux 10-bit), FFmpeg (`libavcodec`/`libswresample`), ALSA, optional VA-API, `VideoDecoderQueue`, `AudioDecoderQueue` (AAC/Opus), and `MediaCodec::Hevc`/VP9/AV1 probing on Windows and Linux; live `Frame::damage_rects()` routing, waitable DXGI frame latency, DPI resize blitting, and AVX2/SSSE3/NEON/SWAR buffer-age dirty-span software presentation; a hardened `HostGpu` WGSL-to-HLSL 5.0 and `SoftwareBackend` WebGPU-ready seam (uniforms, indexed draws, depth textures, `texture_2d` and `sampler`, structs, loops, math builtins, WARP parity); WebAssembly 2.0 Reference Types and 128-bit Fixed-Width SIMD alongside full Wasm 1.0 (bulk memory, multi-value, shared tables, memories and globals, and execution fuel); end-to-end paged PDF export (`--ceri-print-pdf`); Windows UIA, Linux AT-SPI2, macOS NSAccessibility, CDP `Accessibility.*`, `Input.dispatchMouseEvent` modifiers, and `CERI_BACKGROUND=1` unthrottled `requestAnimationFrame` flushes; sandboxed renderer workers (`--ceri-sandboxed-renderer`, Job Objects, restricted tokens and non-Microsoft-binary mitigations on Windows, `seccomp-bpf` and user/net/ipc namespaces on Linux, plus 17-file trust-boundary hardening); and a multi-realm JavaScript engine (ES Modules with ES2025 `import-defer`, Import Attributes `json`/`text`/`bytes`, top-level `using`/`await using`, full HTML Spec `structuredClone` with cycles, DAGs, typed arrays, transfer detaching and `SharedArrayBuffer` rejection, `SubtleCrypto` HMAC for SHA-1/256/384/512, `Headers` multi-`Set-Cookie` via `getSetCookie()`, sparse arrays, Stage-3 decorators, RTL RegExp lookbehind, inline/GC/lexer/parser optimizations, workers, fetch, IndexedDB and Web Crypto digests) passing 99.92% of the pinned `test262` subset (29,489 passed, 23 expected failures, 0 skipped of 29,512 tests; all 817 module tests unskipped). [engine/README.md](engine/README.md) lists what is covered.

Not covered yet: page-exposed `navigator.gpu` WebGPU JS bindings (`HostGpu` WGSL-to-HLSL 5.0 and `SoftwareBackend` seam is in place), page-exposed WebCodecs JS bindings (host `VideoDecoderQueue`, `AudioDecoderQueue`, and `HostImageDecoder` are in place), multisampled WebGL, depth-sorted `preserve-3d`, and WebAssembly threads.

## License

Apache 2.0 or MIT, at your option: [LICENSE-APACHE](LICENSE-APACHE), [LICENSE-MIT](LICENSE-MIT).
