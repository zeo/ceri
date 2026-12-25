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

The engine in [engine/](engine/README.md) is written for this project. It covers:

- HTML, shadow DOM, custom elements, forms and text editing
- CSS layout (flex, grid, tables, multi-column, anchor positioning, container queries), animations, view transitions, filters and 3D transforms
- text in left-to-right and right-to-left scripts, with OpenType shaping, web fonts and colour emoji
- SVG, 2D canvas, WebGL 1 and 2 (drawn on the CPU) and WebGPU
- audio, video, Web Audio and WebCodecs, using Media Foundation on Windows and FFmpeg on Linux
- JavaScript with modules, `Temporal` and `Intl`, and WebAssembly 2.0 with SIMD and threads
- `fetch`, streams, WebSocket, workers, IndexedDB and Web Crypto
- accessibility through UI Automation, AT-SPI2 and NSAccessibility, tagged PDF printing, and the Chrome DevTools Protocol

All 29,512 tests in the part of test262 kept in this repository pass. The [engine README](engine/README.md) goes through each area and lists what is missing.

## License

Apache 2.0 or MIT, at your option: [LICENSE-APACHE](LICENSE-APACHE), [LICENSE-MIT](LICENSE-MIT).
