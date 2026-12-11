#requires -Version 7
param(
    [switch]$SkipBuild,
    [int]$Runs = 10,
    [int]$IdleSeconds = 20,
    [int]$IdleWindows = 3,
    [int]$ColdRuns = 0
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

$elevated = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole('Administrators')
if ($ColdRuns -gt 0 -and -not $elevated) { throw '-ColdRuns empties the file cache of the whole machine, which needs an elevated PowerShell' }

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
using System.IO;
using System.IO.Pipes;
using System.Runtime.InteropServices;
using System.Threading;
using System.Threading.Tasks;

public static class Probe
{
    [StructLayout(LayoutKind.Sequential)]
    struct Rect { public int Left, Top, Right, Bottom; }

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
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] static extern uint GetCompressedFileSizeW(string path, out uint high);
    [DllImport("user32.dll")] static extern bool SetProcessDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll")] static extern uint GetDpiForWindow(IntPtr window);
    [DllImport("user32.dll")] static extern bool EnumWindows(WindowVisitor visitor, IntPtr unused);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] static extern IntPtr GetWindow(IntPtr window, uint relation);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out uint processId);
    [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr window, out Rect rect);
    [DllImport("user32.dll")] static extern IntPtr GetWindowLongPtrW(IntPtr window, int index);
    [DllImport("user32.dll")] static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int width, int height, uint flags);
    [DllImport("user32.dll")] static extern bool PostMessageW(IntPtr window, uint message, IntPtr wide, IntPtr low);

    [StructLayout(LayoutKind.Sequential, Pack = 4)]
    struct Privilege { public uint Count; public long Luid; public uint Attributes; }

    [DllImport("advapi32.dll")] static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);
    [DllImport("advapi32.dll", CharSet = CharSet.Unicode)] static extern bool LookupPrivilegeValueW(string system, string name, out long luid);
    [DllImport("advapi32.dll", SetLastError = true)] static extern bool AdjustTokenPrivileges(IntPtr token, bool disableAll, ref Privilege state, uint length, IntPtr previous, IntPtr returned);
    [DllImport("ntdll.dll")] static extern int NtSetSystemInformation(int kind, ref int value, int length);

    // drops every file page no process has mapped, as a reboot would, so the next launch reads from disk
    public static void EmptyFileCache()
    {
        IntPtr token;
        var privilege = new Privilege { Count = 1, Attributes = 2 };
        if (!OpenProcessToken(Process.GetCurrentProcess().Handle, 0x28, out token)
            || !LookupPrivilegeValueW(null, "SeProfileSingleProcessPrivilege", out privilege.Luid)
            || !AdjustTokenPrivileges(token, false, ref privilege, 0, IntPtr.Zero, IntPtr.Zero)
            || Marshal.GetLastWin32Error() != 0)
            throw new InvalidOperationException("this process may not empty the file cache");
        CloseHandle(token);
        // memory list information, first the modified pages onto standby and then standby itself
        foreach (int command in new[] { 3, 4 })
        {
            int value = command, status = NtSetSystemInformation(80, ref value, 4);
            if (status != 0) throw new InvalidOperationException(string.Format("emptying the file cache failed with 0x{0:X8}", status));
        }
    }

    static readonly IntPtr PerMonitorV2 = new IntPtr(-4);

    public static double Scale;
    static IntPtr shown;

    public static long OnDisk(string path)
    {
        uint high, low = GetCompressedFileSizeW(path, out high);
        return ((long)high << 32) | low;
    }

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

    // milliseconds on the clock when the app wrote to the pipe, and what it wrote: the page's visibility
    public static KeyValuePair<double, string> WaitForPaint(Process root, Stopwatch clock, int timeoutMs, NamedPipeServerStream pipe)
    {
        if (!SetProcessDpiAwarenessContext(PerMonitorV2)) SetThreadDpiAwarenessContext(PerMonitorV2);
        var painted = pipe.WaitForConnectionAsync().ContinueWith(
            done => clock.Elapsed.TotalMilliseconds, TaskContinuationOptions.ExecuteSynchronously);
        IntPtr window = IntPtr.Zero;
        while (!painted.IsCompleted || window == IntPtr.Zero)
        {
            if (clock.ElapsedMilliseconds > timeoutMs)
                throw new TimeoutException(string.Format(
                    "{0} after {1} ms", painted.IsCompleted ? "no window" : "the page did not say it painted", timeoutMs));
            if (window == IntPtr.Zero)
            {
                window = MainWindow(Tree(root));
                if (window == IntPtr.Zero) { Thread.Sleep(1); continue; }
                Scale = GetDpiForWindow(window) / 96.0;
                shown = window;
            }
            // a window opened from a background script can land behind others, where some engines stop drawing;
            // one call is not enough, since the bit was seen missing after a call that succeeded
            if ((GetWindowLongPtrW(window, -20).ToInt64() & 8) == 0) SetWindowPos(window, new IntPtr(-1), 0, 0, 0, 0, 0x13);
            painted.Wait(50);
        }
        using (var reader = new StreamReader(pipe))
            return new KeyValuePair<double, string>(painted.Result, reader.ReadToEnd());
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
    $script:launch++
    $name = "ceri-bench-$PID-$script:launch"
    $env:BENCH_PAINTED = "\\.\pipe\$name"
    $pipe = [IO.Pipes.NamedPipeServerStream]::new($name, 'In', 1, 'Byte', 'Asynchronous', 64, 64)
    try {
        $clock = [Diagnostics.Stopwatch]::StartNew()
        $process = [Diagnostics.Process]::Start($App.exe, $App.arguments)
        $painted = [Probe]::WaitForPaint($process, $clock, 30000, $pipe)
    }
    catch { throw "$($App.exe): $($_.Exception.InnerException.Message)" }
    finally { $pipe.Dispose() }
    # a hidden page gets no frames, and its launch time and idle cpu would say nothing about the app
    if ($painted.Value -ne 'visible') { throw "$($App.exe): the page is $($painted.Value), so its window is not being drawn" }
    @{ id = $process.Id; ms = $painted.Key }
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

function Median($Sorted) {
    [Math]::Round(($Sorted[[Math]::Floor(($Sorted.Count - 1) / 2)] + $Sorted[[Math]::Ceiling(($Sorted.Count - 1) / 2)]) / 2, 1)
}

function Measure-App($App) {
    Start-App $App | Out-Null
    $paint = @(1..$Runs | ForEach-Object { (Start-App $App).ms } | Sort-Object)

    $cold = @(1..$ColdRuns | Where-Object { $ColdRuns } | ForEach-Object {
            Stop-App $App
            [Probe]::EmptyFileCache()
            (Start-App $App).ms
        } | Sort-Object)

    $id = (Start-App $App).id
    Start-Sleep 5
    $settled = Tree $id
    $webview = $settled | Where-Object Name -eq 'msedgewebview2.exe' | Select-Object -First 1
    # the runtime keeps a second name for most of its files under ResiliencyLinks, and one file is counted once;
    # windows stores it compressed, so what it takes on disk is well under the length of its files
    $runtime = $webview ? (Get-ChildItem (Split-Path $webview.ExecutablePath) -Recurse -File |
            Where-Object { $_.LinkType -ne 'HardLink' -or $_.FullName -notmatch '\\ResiliencyLinks\\' } |
            ForEach-Object { [Probe]::OnDisk($_.FullName) } | Measure-Object -Sum).Sum : 0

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
        paintMedianMs   = Median $paint
        coldPaintMs     = @($cold | ForEach-Object { [Math]::Round($_, 1) })
        coldMedianMs    = $cold ? (Median $cold) : $null
        workingSetBytes = [long]($settled | Measure-Object WorkingSetSize -Sum).Sum
        privateBytes    = [long]($settled | Measure-Object PrivatePageCount -Sum).Sum
        processes       = $settled.Count
        idleCpuMs       = $idle
        idleCpuMedianMs = [long](Median $idle)
        runtimeBytes    = [long]$runtime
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
    Remove-Item Env:WEBVIEW2_USER_DATA_FOLDER, Env:BENCH_PAINTED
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
    coldRuns    = $ColdRuns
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
Row 'On disk with the engine it draws with' { & $megabytes ($_.unpackedBytes + $_.runtimeBytes) }
Row "Start to first paint, warm, median of $Runs (min to max)" { '{0:N0} ms ({1:N0} to {2:N0})' -f $_.paintMedianMs, $_.paintMs[0], $_.paintMs[-1] }
if ($ColdRuns) { Row "Start to first paint with the file cache emptied, median of $ColdRuns (min to max)" { '{0:N0} ms ({1:N0} to {2:N0})' -f $_.coldMedianMs, $_.coldPaintMs[0], $_.coldPaintMs[-1] } }
Row 'Working set' { & $megabytes $_.workingSetBytes }
Row 'Private bytes' { & $megabytes $_.privateBytes }
Row 'Processes' { $_.processes }
Row "CPU over $IdleSeconds s idle, median of $IdleWindows windows (min to max)" { '{0:N0} ms ({1:N0} to {2:N0})' -f $_.idleCpuMedianMs, $_.idleCpuMs[0], $_.idleCpuMs[-1] }
