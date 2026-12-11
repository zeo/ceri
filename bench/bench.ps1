#requires -Version 7
param(
    [switch]$SkipBuild,
    [int]$Runs = 10,
    [int]$IdleSeconds = 20,
    [int]$IdleWindows = 3
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

$repo = Split-Path $PSScriptRoot
$out = Join-Path $PSScriptRoot 'out'
$data = Join-Path $out 'data'
# ceri keeps its profile here and tauri makes an empty folder, and neither takes another place
$profiles = "$env:LOCALAPPDATA\ceri-bench", "$env:LOCALAPPDATA\ceri.bench.tauri"

$apps = [ordered]@{
    'Electron'         = @{
        exe       = "$PSScriptRoot\electron\dist\win-unpacked\bench.exe"
        arguments = "--user-data-dir=`"$data\electron`""
        unpacked  = "$PSScriptRoot\electron\dist\win-unpacked"
        installer = "$PSScriptRoot\electron\dist\bench Setup *.exe"
    }
    'Tauri (WebView2)' = @{
        exe       = "$PSScriptRoot\tauri\src-tauri\target\release\bench.exe"
        arguments = ''
        unpacked  = "$PSScriptRoot\tauri\src-tauri\target\release\bench.exe"
        installer = "$PSScriptRoot\tauri\src-tauri\target\release\bundle\nsis\bench_*-setup.exe"
    }
    'ceri'             = @{
        exe       = "$out\ceri\app\bench.exe"
        arguments = ''
        unpacked  = "$out\ceri\app"
        installer = "$out\ceri\bench_*-setup.exe"
    }
}

# wry hands WebView2 a data folder of its own, and this variable is the one thing that outranks it
$env:WEBVIEW2_USER_DATA_FOLDER = "$data\tauri"

function Build($Folder, [scriptblock]$Steps) {
    Push-Location $Folder
    try { & $Steps | Out-Host } finally { Pop-Location }
}

if (-not $SkipBuild) {
    Build "$PSScriptRoot\electron" { npm ci --no-fund --no-audit; npx electron-builder --win nsis }
    Build "$PSScriptRoot\tauri" { npm ci --no-fund --no-audit; npx tauri build }
    # the bundler only writes into an empty folder
    Remove-Item "$out\ceri" -Recurse -Force -ErrorAction Ignore
    Build $repo {
        cargo build --release --bin ceri_bundle
        target\release\ceri_bundle.exe --project bench\ceri --output bench\out\ceri
    }
}

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Threading;

public static class Probe
{
    [StructLayout(LayoutKind.Sequential)]
    struct Rect { public int Left, Top, Right, Bottom; }

    [StructLayout(LayoutKind.Sequential)]
    struct Point { public int X, Y; }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct ProcessEntry
    {
        public uint Size, Usage, ProcessId;
        public IntPtr DefaultHeap;
        public uint Module, Threads, ParentProcessId;
        public int Priority;
        public uint Flags;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 260)] public string Name;
    }

    delegate bool WindowVisitor(IntPtr window, IntPtr unused);

    [DllImport("kernel32.dll")] static extern IntPtr CreateToolhelp32Snapshot(uint flags, uint processId);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] static extern bool Process32FirstW(IntPtr snapshot, ref ProcessEntry entry);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] static extern bool Process32NextW(IntPtr snapshot, ref ProcessEntry entry);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr handle);
    [DllImport("user32.dll")] static extern bool SetProcessDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll")] static extern uint GetDpiForWindow(IntPtr window);
    [DllImport("user32.dll")] static extern bool EnumWindows(WindowVisitor visitor, IntPtr unused);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] static extern IntPtr GetWindow(IntPtr window, uint relation);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out uint processId);
    [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr window, out Rect rect);
    [DllImport("user32.dll")] static extern bool ClientToScreen(IntPtr window, ref Point point);
    [DllImport("user32.dll")] static extern IntPtr GetWindowLongPtrW(IntPtr window, int index);
    [DllImport("user32.dll")] static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int width, int height, uint flags);
    [DllImport("user32.dll")] static extern bool PostMessageW(IntPtr window, uint message, IntPtr wide, IntPtr low);
    [DllImport("user32.dll")] static extern IntPtr GetDC(IntPtr window);
    [DllImport("user32.dll")] static extern int ReleaseDC(IntPtr window, IntPtr dc);
    [DllImport("gdi32.dll")] static extern uint GetPixel(IntPtr dc, int x, int y);

    static readonly IntPtr PerMonitorV2 = new IntPtr(-4);

    public static double Scale;
    static IntPtr shown;

    public static void Close()
    {
        PostMessageW(shown, 0x10, IntPtr.Zero, IntPtr.Zero);
        shown = IntPtr.Zero;
    }

    static HashSet<uint> Tree(Process root)
    {
        var parents = new List<KeyValuePair<uint, uint>>();
        var entry = new ProcessEntry { Size = (uint)Marshal.SizeOf<ProcessEntry>() };
        IntPtr snapshot = CreateToolhelp32Snapshot(2, 0);
        for (bool more = Process32FirstW(snapshot, ref entry); more; more = Process32NextW(snapshot, ref entry))
            parents.Add(new KeyValuePair<uint, uint>(entry.ProcessId, entry.ParentProcessId));
        CloseHandle(snapshot);

        var tree = new HashSet<uint> { (uint)root.Id };
        for (int before = 0; before != tree.Count;)
        {
            before = tree.Count;
            foreach (var pair in parents)
                if (tree.Contains(pair.Value) && !tree.Contains(pair.Key) && StartedAfter(pair.Key, root))
                    tree.Add(pair.Key);
        }
        return tree;
    }

    // a parent id outlives its process and gets reused, so an older process is no descendant
    static bool StartedAfter(uint processId, Process root)
    {
        try { return Process.GetProcessById((int)processId).StartTime >= root.StartTime; }
        catch (Exception) { return false; }
    }

    static IntPtr MainWindow(HashSet<uint> tree)
    {
        IntPtr found = IntPtr.Zero;
        EnumWindows((window, unused) =>
        {
            uint processId;
            Rect client;
            GetWindowThreadProcessId(window, out processId);
            if (!tree.Contains(processId) || !IsWindowVisible(window) || GetWindow(window, 4) != IntPtr.Zero) return true;
            if (!GetClientRect(window, out client) || client.Right == 0 || client.Bottom == 0) return true;
            found = window;
            return false;
        }, IntPtr.Zero);
        return found;
    }

    // milliseconds on the clock when the centre of the app's window first shows the page's marker
    public static double WaitForPaint(Process root, Stopwatch clock, int timeoutMs)
    {
        if (!SetProcessDpiAwarenessContext(PerMonitorV2)) SetThreadDpiAwarenessContext(PerMonitorV2);
        IntPtr screen = GetDC(IntPtr.Zero), window = IntPtr.Zero;
        var centre = new Point();
        uint colour = 0;
        try
        {
            while (clock.ElapsedMilliseconds < timeoutMs)
            {
                if (window == IntPtr.Zero)
                {
                    window = MainWindow(Tree(root));
                    if (window == IntPtr.Zero) { Thread.Sleep(1); continue; }
                    Scale = GetDpiForWindow(window) / 96.0;
                    shown = window;
                }
                // a window opened from a background script can land behind others, where the screen shows
                // something else; one call is not enough, since the bit was seen missing after a call that succeeded
                if ((GetWindowLongPtrW(window, -20).ToInt64() & 8) == 0) SetWindowPos(window, new IntPtr(-1), 0, 0, 0, 0, 0x13);
                Rect client;
                GetClientRect(window, out client);
                centre = new Point { X = client.Right / 2, Y = client.Bottom / 2 };
                ClientToScreen(window, ref centre);
                colour = GetPixel(screen, centre.X, centre.Y);
                if (Near(colour, 18) && Near(colour >> 8, 200) && Near(colour >> 16, 90)) return clock.Elapsed.TotalMilliseconds;
            }
        }
        finally { ReleaseDC(IntPtr.Zero, screen); }
        throw new TimeoutException(string.Format(
            "no marker after {0} ms: window 0x{1:X}, probed screen pixel {2},{3}, last colour rgb({4},{5},{6})",
            timeoutMs, window.ToInt64(), centre.X, centre.Y, colour & 255, (colour >> 8) & 255, (colour >> 16) & 255));
    }

    static bool Near(uint channel, int wanted)
    {
        return Math.Abs((int)(channel & 255) - wanted) <= 3;
    }
}
'@

function Running($App) {
    @(Get-CimInstance Win32_Process |
            Where-Object { $_.ExecutablePath -eq $App.exe -or ($_.CommandLine -and $_.CommandLine.Contains($data)) })
}

function Stop-App($App) {
    # a killed chromium starts its next launch by repairing its caches, so the window is closed first
    # and only what is still running five seconds later is killed
    [Probe]::Close()
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while ($left = Running $App) {
        if ($clock.Elapsed.TotalSeconds -gt 30) { throw "could not stop $($App.exe)" }
        if ($clock.Elapsed.TotalSeconds -gt 5) { $left | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction Ignore } }
        Start-Sleep -Milliseconds 100
    }
}

function Start-App($App) {
    Stop-App $App
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $process = [Diagnostics.Process]::Start($App.exe, $App.arguments)
    try { @{ id = $process.Id; ms = [Probe]::WaitForPaint($process, $clock, 30000) } }
    catch { throw "$($App.exe): $($_.Exception.InnerException.Message)" }
}

function Tree($Id) {
    $all = Get-CimInstance Win32_Process
    $tree = @($all | Where-Object ProcessId -eq $Id)
    do {
        $n = $tree.Count
        $tree = @($tree + ($all | Where-Object { $child = $_
                    $tree | Where-Object { $_.ProcessId -eq $child.ParentProcessId -and $_.CreationDate -le $child.CreationDate } }) |
                Sort-Object ProcessId -Unique)
    } while ($tree.Count -ne $n)
    $tree
}

function Size($Path) {
    (Get-ChildItem $Path -Recurse -File | Measure-Object Length -Sum).Sum
}

function Measure-App($App) {
    Start-App $App | Out-Null
    $paint = @(1..$Runs | ForEach-Object { (Start-App $App).ms } | Sort-Object)

    $id = (Start-App $App).id
    Start-Sleep 5
    $settled = Tree $id
    $webview = $settled | Where-Object Name -eq 'msedgewebview2.exe' | Select-Object -First 1

    $idle = @(1..$IdleWindows | ForEach-Object {
            $first = @{}
            $last = @{}
            $clock = [Diagnostics.Stopwatch]::StartNew()
            do {
                $done = $clock.Elapsed.TotalSeconds -ge $IdleSeconds
                $late = $last.Count -gt 0
                foreach ($process in Tree $id) {
                    $time = $process.KernelModeTime + $process.UserModeTime
                    if (-not $first.ContainsKey($process.ProcessId)) { $first[$process.ProcessId] = $late ? 0 : $time }
                    $last[$process.ProcessId] = $time
                }
                if (-not $done) { Start-Sleep -Milliseconds ([Math]::Clamp(($IdleSeconds - $clock.Elapsed.TotalSeconds) * 1000, 1, 1000)) }
            } until ($done)
            [long][Math]::Round(($last.Keys | ForEach-Object { $last[$_] - $first[$_] } | Measure-Object -Sum).Sum / 10000)
        } | Sort-Object)
    Stop-App $App

    [ordered]@{
        installerBytes  = (Get-Item $App.installer).Length
        unpackedBytes   = [long](Size $App.unpacked)
        paintMs         = @($paint | ForEach-Object { [Math]::Round($_, 1) })
        paintMedianMs   = [Math]::Round(($paint[[Math]::Floor(($Runs - 1) / 2)] + $paint[[Math]::Ceiling(($Runs - 1) / 2)]) / 2, 1)
        workingSetBytes = [long]($settled | Measure-Object WorkingSetSize -Sum).Sum
        privateBytes    = [long]($settled | Measure-Object PrivatePageCount -Sum).Sum
        processes       = $settled.Count
        idleCpuMs       = $idle
        idleCpuMedianMs = [long][Math]::Round(($idle[[Math]::Floor(($IdleWindows - 1) / 2)] + $idle[[Math]::Ceiling(($IdleWindows - 1) / 2)]) / 2)
        webview2        = $webview ? (Get-Item $webview.ExecutablePath).VersionInfo.ProductVersion : $null
    }
}

$results = [ordered]@{}
try {
    foreach ($name in $apps.Keys) { $results[$name] = Measure-App $apps[$name] }
}
finally {
    foreach ($app in $apps.Values) { Stop-App $app }
    Remove-Item (@($data) + $profiles) -Recurse -Force -ErrorAction Ignore
    Remove-Item Env:WEBVIEW2_USER_DATA_FOLDER
}

$os = Get-CimInstance Win32_OperatingSystem
$revision = git -C $repo rev-parse --short HEAD
$dirty = (git -C $repo status --porcelain -- engine src build Cargo.toml Cargo.lock) ? ', uncommitted changes' : ''
$report = [ordered]@{
    date        = Get-Date -Format 'yyyy-MM-dd'
    machine     = [ordered]@{
        cpu     = @(Get-CimInstance Win32_Processor)[0].Name.Trim()
        ramGB   = [int][Math]::Round((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory / 1GB)
        windows = "$($os.Caption) $($os.Version)"
        scale   = [Probe]::Scale
    }
    versions    = [ordered]@{
        electron = (Get-Content "$PSScriptRoot\electron\package.json" | ConvertFrom-Json).devDependencies.electron
        tauri    = (Select-String '^tauri = \{ version = "=([^"]+)"' "$PSScriptRoot\tauri\src-tauri\Cargo.toml").Matches[0].Groups[1].Value
        webview2 = $results['Tauri (WebView2)'].webview2
        ceri     = "$((Select-String '^version = "([^"]+)"' "$repo\Cargo.toml").Matches[0].Groups[1].Value) ($revision$dirty)"
    }
    runs        = $Runs
    idleSeconds = $IdleSeconds
    idleWindows = $IdleWindows
    results     = $results
}
foreach ($result in $results.Values) { $result.Remove('webview2') }
$report | ConvertTo-Json -Depth 4 | Set-Content "$PSScriptRoot\results.json"

function Row($Label, [scriptblock]$Cell) {
    "| $Label | $(($results.Values | ForEach-Object $Cell) -join ' | ') |"
}
$megabytes = { param($bytes) '{0:N1} MB' -f ($bytes / 1MB) }

"| | $($results.Keys -join ' | ') |"
"| --- | $(($results.Keys | ForEach-Object { '---:' }) -join ' | ') |"
Row 'Installer' { & $megabytes $_.installerBytes }
Row 'Unpacked app on disk' { & $megabytes $_.unpackedBytes }
Row "Start to first paint, median of $Runs (min to max)" { '{0:N0} ms ({1:N0} to {2:N0})' -f $_.paintMedianMs, $_.paintMs[0], $_.paintMs[-1] }
Row 'Working set' { & $megabytes $_.workingSetBytes }
Row 'Private bytes' { & $megabytes $_.privateBytes }
Row 'Processes' { $_.processes }
Row "CPU over $IdleSeconds s idle, median of $IdleWindows windows (min to max)" { '{0:N0} ms ({1:N0} to {2:N0})' -f $_.idleCpuMedianMs, $_.idleCpuMs[0], $_.idleCpuMs[-1] }
