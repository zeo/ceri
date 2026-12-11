# bench

One small app built three ways (Electron, Tauri on WebView2, ceri) and a script that builds all three, measures them and prints a table. Windows x64 only.

## Run

```powershell
pwsh bench\bench.ps1
```

It needs Node 22 with npm, Rust with the MSVC toolchain and PowerShell 7. The first build downloads Electron and NSIS. Each app opens its window a dozen times, above other windows, and the script fails if a page says it is hidden, so run it on a desktop that is showing and leave the machine alone until the table prints: other work on it moves the launch times and the idle CPU. A full run with the defaults takes about five minutes after the builds.

| Parameter | Default | |
| --- | --- | --- |
| `-SkipBuild` | off | measure what the last run built |
| `-Runs` | 10 | timed launches per app |
| `-IdleSeconds` | 20 | length of the idle CPU window |
| `-IdleWindows` | 3 | idle CPU windows measured back to back |
| `-ColdRuns` | 0 | launches timed with the file cache emptied first; needs an elevated PowerShell |

The table goes to stdout. `bench\results.json` holds the same numbers with every launch time, the machine (CPU, RAM, Windows build, display scale), the date and the versions of Electron, Tauri, the WebView2 runtime and ceri.

To rebuild and measure again after a change to ceri alone, bundle the ceri app and skip the other builds:

```powershell
Remove-Item bench\out\ceri -Recurse -Force
cargo run --release --bin ceri_bundle -- --project bench\ceri --output bench\out\ceri
pwsh bench\bench.ps1 -SkipBuild
```

## The app

`web/` is the whole UI and all three apps load the same files: a heading with a gradient, a text field and a button that call one native command, `greet(name)`, and 200 rows built in JavaScript and laid out in a grid. `main.js` picks the bridge it finds: `window.__TAURI__`, the `window.bench` that Electron's preload exposes, or `window.ceri`.

After the rows are in, the script asks for an animation frame, asks for another from inside it, and from that second one calls a second command, `painted`, with `document.visibilityState`. Each app's `painted` writes that word to the named pipe in `BENCH_PAINTED` and does nothing when the variable is unset. That write is the first paint measurement.

## What each number means

**Installer** is the size of the setup executable each builder writes: NSIS for Electron and Tauri, the `ceri_bundle` setup for ceri. Tauri's installer does not carry WebView2. It expects the runtime Windows 11 ships with and downloads it where it is missing.

**On disk with the engine it draws with** adds the WebView2 runtime to Tauri's folder: the version folder of the `msedgewebview2.exe` the app actually started, each file counted once and at the size it takes on disk (Windows stores the runtime compressed; its files are 958 MB long and took 535 MB here). Windows 11 ships that runtime and every WebView2 app shares it, so this is what the app needs present, and less than that is new on a machine that has it. Electron and ceri carry their engines, so their number does not change.

**Unpacked app on disk** is the app folder each builder leaves before it is packed: `win-unpacked` for Electron, `app` for ceri and the single executable for Tauri, which has no other files. Nothing is installed, so the numbers leave out each uninstaller and the WebView2 runtime that Tauri borrows from the system (several hundred MB, shared with every other WebView2 app).

**Start to first paint** runs from just before `Process.Start` to the moment the app connects to the pipe. A second animation frame cannot start until the first has been drawn with the rows in it, so the call comes after the engine has produced that frame; it is the engine's word and comes before the pixels reach the glass. An earlier version of this script read the screen pixel instead, and its medians were later by about 30 ms for Electron, 50 ms for ceri and 240 ms for Tauri, so numbers from the two methods do not compare. In ceri the call arrived 7 to 8 ms after a present in three logged launches. The script still finds the window by walking the process tree and keeps it above other windows without giving it focus, because an engine may stop drawing a covered window. Every launch is a fresh process with no other instance running. Between launches the window is closed the way its close button would close it, so no app starts by recovering from a kill. One launch per app is thrown away first, so all three are measured with their files already in the file cache: this is a warm start. The table gives the median with the fastest and slowest launch.

**Start to first paint with the file cache emptied** is the same measurement after the script has dropped every file page that no running process has mapped, which is what a reboot leaves. It needs an elevated PowerShell, because it empties the cache for the whole machine, and it prints only with `-ColdRuns`. Files another running program has mapped stay in memory, so close other WebView2 and Electron apps first or Tauri and Electron start warmer than they would after a reboot.

**Working set** and **private bytes** are summed over the app's whole process tree five seconds after first paint, with the window left alone. For Tauri the tree includes the `msedgewebview2.exe` processes. Working set counts shared pages once per process, so it overstates the multi-process apps somewhat; private bytes does not have that problem. **Processes** is the size of that tree.

**CPU over idle** is the kernel and user time the tree used during each idle window; the first starts after the same five seconds and the rest follow it. All three apps spend it in bursts, so the table gives the median window with the least and the most. The tree is sampled about once a second, so a process that starts or exits inside the window still counts for what it used.

## What was left at defaults

Each app is what its own starter gives, less the parts this app has no use for.

- Electron: `electron-builder` with its default NSIS target (one click, per user), asar on, sandbox and context isolation on, the stock menu bar. `useContentSize` is set so the page area is 900x600 as in the other two.
- Tauri: the `create-tauri-app` 4.7.5 vanilla template without `tauri-plugin-opener`, `serde` and the mobile `lib.rs` split. The release profile is the template's own (`codegen-units = 1`, `lto = true`, `opt-level = 3`, `panic = "abort"`, `strip = true`); nothing was added to it.
- ceri: the release profile of the repo root, default features, the page compiled into the executable with `ceri_build::embed`.

Versions are pinned in `electron/package.json`, `tauri/package.json` and `tauri/src-tauri/Cargo.toml`.

## What the script leaves behind

Nothing outside `bench/`. Electron's user data and Tauri's WebView2 data go to `bench\out\data`, which the script deletes when it finishes. ceri keeps its profile in `%LOCALAPPDATA%\ceri-bench` and Tauri makes an empty `%LOCALAPPDATA%\ceri.bench.tauri`; the script deletes both. Processes left over from an interrupted run are found by the exact path of each app's executable, or by the bench data folder on their command line, and killed before the next launch.
