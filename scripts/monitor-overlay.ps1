# Transparent click-through real-time telemetry overlay & post-game diagnostic reporter for foxhound / VIctory.
# Features:
#   - Single-instance mutex (never launches duplicate overlays or double-writes reports).
#   - Borderless, always-on-top, click-through (WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_NOACTIVATE) HUD
#     with WDA_EXCLUDEFROMCAPTURE (never pollutes F8 screenshots or black-screen detection) and
#     Per-Monitor-V2 DPI awareness (accurate coordinates on 125%/150% scaled 1440p/4K displays).
#   - Ultra-low-overhead real-time monitoring:
#       * NVIDIA GPU utilization, VRAM used/total, temperature (cached nvidia-smi path, 2s cadence)
#       * victory.exe RAM working set, private commit, and reliable Win32 GetExitCodeProcess capture
#       * Clean ANSI-stripped, severity-aware victory.exe log tailing: exact foxhound FPS / frame-ms /
#         CPU-preparing / dropped-draws parser, 1% Low & P10 FPS stats, zero-false-positive issue alerts
#       * Zero-stutter 32x18 GDI StretchBlt + GetDIBits sampling every 3s (2.3 KB buffer, no 4K bitmap alloc)
#   - Responsive global hotkeys (dedicated 100 ms poller with latched 0x0001 detection):
#       * F8: Bookmark current visual glitch (saves a PNG screenshot + full snapshot into the report)
#       * F9: Stop monitor early and generate the Markdown diagnostic report immediately
#   - Auto-generates a structured Markdown + JSON report when victory.exe exits:
#       %LOCALAPPDATA%\victory\telemetry\report-<timestamp>.md
param(
    [ValidateSet('TopLeft', 'TopRight', 'BottomLeft', 'BottomRight')][string]$Corner = 'TopLeft',
    [ValidateRange(0.25, 0.95)][double]$Opacity = 0.70,
    [string]$LogDir = '',
    [string]$OutDir = '',
    [int]$SampleMs = 1000,
    [ValidateRange(1, 15)][int]$ScreenSampleSec = 3,
    [ValidateRange(1, 10)][int]$GpuSampleSec = 2
)
$ErrorActionPreference = 'Continue'

# Single-instance guard so launching twice never creates duplicate overlays/reports
$createdNew = $false
$instanceMutex = New-Object System.Threading.Mutex($true, 'Local\FoxhoundMonitorOverlay', [ref]$createdNew)
if (-not $createdNew) {
    $instanceMutex.Dispose()
    return
}

Add-Type -AssemblyName System.Windows.Forms, System.Drawing

# Win32 + GDI helpers compiled via temp .cs file (works cleanly in both Windows PowerShell 5.1 and PowerShell 7).
$csPath = Join-Path ([IO.Path]::GetTempPath()) ('foxmon-' + [guid]::NewGuid().ToString('N') + '.cs')
[IO.File]::WriteAllText($csPath, @"
using System;
using System.Runtime.InteropServices;
using System.Text;

namespace FoxMonitor {
[StructLayout(LayoutKind.Sequential)]
public struct RECT { public int Left, Top, Right, Bottom; }

[StructLayout(LayoutKind.Sequential)]
public struct BITMAPINFOHEADER {
    public uint biSize;
    public int biWidth;
    public int biHeight;
    public ushort biPlanes;
    public ushort biBitCount;
    public uint biCompression;
    public uint biSizeImage;
    public int biXPelsPerMeter;
    public int biYPelsPerMeter;
    public uint biClrUsed;
    public uint biClrImportant;
}

[StructLayout(LayoutKind.Sequential)]
public struct BITMAPINFO {
    public BITMAPINFOHEADER bmiHeader;
    public uint bmiColors;
}

public static class Win32 {
    public const int GWL_EXSTYLE = -20;
    public const int WS_EX_LAYERED = 0x80000;
    public const int WS_EX_TRANSPARENT = 0x20;
    public const int WS_EX_TOPMOST = 0x8;
    public const int WS_EX_TOOLWINDOW = 0x80;
    public const int WS_EX_NOACTIVATE = 0x08000000;
    public const uint WDA_EXCLUDEFROMCAPTURE = 0x00000011;
    private const int COLORONCOLOR = 3;
    private const uint SRCCOPY = 0x00CC0020;

    [DllImport("user32.dll")] public static extern int GetWindowLong(IntPtr hWnd, int nIndex);
    [DllImport("user32.dll")] public static extern int SetWindowLong(IntPtr hWnd, int nIndex, int dwNewLong);
    [DllImport("user32.dll")] public static extern bool SetWindowDisplayAffinity(IntPtr hWnd, uint dwAffinity);
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr value);
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT lpRect);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern int GetWindowText(IntPtr hWnd, StringBuilder lpString, int nMaxCount);
    public static string GetWindowTitle(IntPtr hWnd) {
        StringBuilder sb = new StringBuilder(256);
        int len = GetWindowText(hWnd, sb, sb.Capacity);
        return len > 0 ? sb.ToString() : "";
    }
    [DllImport("user32.dll")] public static extern short GetAsyncKeyState(int vKey);
    [DllImport("user32.dll")] private static extern IntPtr GetDC(IntPtr hWnd);
    [DllImport("user32.dll")] private static extern int ReleaseDC(IntPtr hWnd, IntPtr hDC);
    [DllImport("kernel32.dll")] public static extern bool GetExitCodeProcess(IntPtr hProcess, out uint lpExitCode);

    [DllImport("gdi32.dll")] private static extern IntPtr CreateCompatibleDC(IntPtr hDC);
    [DllImport("gdi32.dll")] private static extern bool DeleteDC(IntPtr hDC);
    [DllImport("gdi32.dll")] private static extern IntPtr CreateCompatibleBitmap(IntPtr hDC, int nWidth, int nHeight);
    [DllImport("gdi32.dll")] private static extern IntPtr SelectObject(IntPtr hDC, IntPtr hObject);
    [DllImport("gdi32.dll")] private static extern bool DeleteObject(IntPtr hObject);
    [DllImport("gdi32.dll")] private static extern int SetStretchBltMode(IntPtr hDC, int mode);
    [DllImport("gdi32.dll")] private static extern bool StretchBlt(
        IntPtr hdcDest, int xDest, int yDest, int wDest, int hDest,
        IntPtr hdcSrc, int xSrc, int ySrc, int wSrc, int hSrc, uint rop);
    [DllImport("gdi32.dll")] private static extern int GetDIBits(
        IntPtr hdc, IntPtr hbmp, uint uStartScan, uint cScanLines,
        [Out] byte[] lpvBits, ref BITMAPINFO lpbi, uint uUsage);

    public static bool SampleWindow32x18(IntPtr hwnd, out double blackPct, out double whitePct, out string hash) {
        blackPct = 0.0;
        whitePct = 0.0;
        hash = "";
        RECT rect;
        if (!GetWindowRect(hwnd, out rect)) return false;
        int w = rect.Right - rect.Left;
        int h = rect.Bottom - rect.Top;
        if (w < 320 || h < 180) return false;

        const int gw = 32;
        const int gh = 18;
        IntPtr srcDc = IntPtr.Zero;
        IntPtr memDc = IntPtr.Zero;
        IntPtr hBmp = IntPtr.Zero;
        IntPtr oldObj = IntPtr.Zero;
        try {
            srcDc = GetDC(IntPtr.Zero);
            if (srcDc == IntPtr.Zero) return false;
            memDc = CreateCompatibleDC(srcDc);
            if (memDc == IntPtr.Zero) return false;
            hBmp = CreateCompatibleBitmap(srcDc, gw, gh);
            if (hBmp == IntPtr.Zero) return false;
            oldObj = SelectObject(memDc, hBmp);
            SetStretchBltMode(memDc, COLORONCOLOR);
            if (!StretchBlt(memDc, 0, 0, gw, gh, srcDc, rect.Left, rect.Top, w, h, SRCCOPY)) return false;

            BITMAPINFO bmi = new BITMAPINFO();
            bmi.bmiHeader.biSize = (uint)Marshal.SizeOf(typeof(BITMAPINFOHEADER));
            bmi.bmiHeader.biWidth = gw;
            bmi.bmiHeader.biHeight = -gh; // top-down BGRA
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = 0;

            byte[] pixels = new byte[gw * gh * 4];
            if (GetDIBits(memDc, hBmp, 0, (uint)gh, pixels, ref bmi, 0) == 0) return false;

            int total = gw * gh;
            int black = 0;
            int white = 0;
            StringBuilder sb = new StringBuilder(total);
            for (int i = 0; i < pixels.Length; i += 4) {
                int b = pixels[i];
                int g = pixels[i + 1];
                int r = pixels[i + 2];
                if (r <= 12 && g <= 12 && b <= 12) black++;
                if (r >= 238 && g >= 238 && b >= 238) white++;
                int luma = (int)(0.299 * r + 0.587 * g + 0.114 * b);
                sb.Append((char)('0' + (luma / 16)));
            }
            blackPct = Math.Round(100.0 * black / total, 1);
            whitePct = Math.Round(100.0 * white / total, 1);
            hash = sb.ToString();
            return true;
        } finally {
            if (memDc != IntPtr.Zero && oldObj != IntPtr.Zero) SelectObject(memDc, oldObj);
            if (hBmp != IntPtr.Zero) DeleteObject(hBmp);
            if (memDc != IntPtr.Zero) DeleteDC(memDc);
            if (srcDc != IntPtr.Zero) ReleaseDC(IntPtr.Zero, srcDc);
        }
    }
}
}
"@)
Add-Type -Path $csPath
Remove-Item $csPath -Force -ErrorAction SilentlyContinue

# Enable Per-Monitor-V2 DPI awareness before creating any WinForms control or reading Screen.Bounds.
try {
    if (-not [FoxMonitor.Win32]::SetProcessDpiAwarenessContext([IntPtr](-4))) {
        [void][FoxMonitor.Win32]::SetProcessDPIAware()
    }
} catch {
    try { [void][FoxMonitor.Win32]::SetProcessDPIAware() } catch { }
}

if (-not $LogDir) { $LogDir = Join-Path $env:LOCALAPPDATA 'victory\logs' }
if (-not $OutDir) { $OutDir = Join-Path $env:LOCALAPPDATA 'victory\telemetry' }
New-Item -ItemType Directory -Force $OutDir | Out-Null

$monitorStartTime = Get-Date
$stamp = $monitorStartTime.ToString('yyyyMMdd-HHmmss')
$reportMd = Join-Path $OutDir "report-$stamp.md"
$reportJson = Join-Path $OutDir "events-$stamp.json"
$shotsDir = Join-Path $OutDir "shots-$stamp"
$ansiRegex = '\x1b\[[0-9;]*[A-Za-z]'

# Resolve nvidia-smi once at startup (avoids per-tick PATH search overhead).
$nvidiaSmiCmd = Get-Command 'nvidia-smi' -ErrorAction SilentlyContinue
if ($nvidiaSmiCmd) { $nvidiaSmiPath = $nvidiaSmiCmd.Source } else { $nvidiaSmiPath = $null }

# Capture static environment snapshot once at startup.
$envInfo = [ordered]@{
    OsVersion     = [Environment]::OSVersion.VersionString
    GpuName       = 'Unknown'
    DriverVersion = 'Unknown'
}
if ($nvidiaSmiPath) {
    try {
        $gpuMeta = & $nvidiaSmiPath --query-gpu=name,driver_version --format=csv,noheader 2>$null | Select-Object -First 1
        if ($gpuMeta -and $gpuMeta -match '^([^,]+),\s*(.+)$') {
            $envInfo.GpuName = $Matches[1].Trim()
            $envInfo.DriverVersion = $Matches[2].Trim()
        }
    } catch { }
}

# Session state & counters
$state = [ordered]@{
    StartedAt            = $monitorStartTime.ToString('yyyy-MM-dd HH:mm:ss')
    EndedAt              = ''
    GameSeen             = $false
    GameExited           = $false
    StoppedByF9          = $false
    GamePid              = 0
    ExitCode             = $null
    ExitCodeHex          = 'N/A'
    ExitSummary          = 'N/A'
    ActiveLogFile        = ''
    LogOffset            = [long]0
    Samples              = 0
    PeakVramMiB          = 0
    TotalVramMiB         = 0
    PeakRamMiB           = 0
    PeakCommitMiB        = 0
    MaxGpuTempC          = 0
    MinFps               = 999.0
    MaxFrameMs           = 0.0
    FpsSum               = 0.0
    FpsCount             = 0
    CpuPrepSum           = 0.0
    CpuPrepCount         = 0
    MaxDroppedNoPipeline = 0
    LastTileNoHeapCount  = 0
    LightFpsSum          = 0.0
    LightFpsCount        = 0
    LightFpsMax          = 0.0
    MedFpsSum            = 0.0
    MedFpsCount          = 0
    HeavyFpsSum          = 0.0
    HeavyFpsCount        = 0
    HeavyFpsMin          = 999.0
    SubmitMsSum          = 0.0
    SubmitMsCount        = 0
    SubmitMsMax          = 0.0
    PresentWaitSum       = 0.0
    PresentWaitCount     = 0
    PresentWaitMax       = 0.0
    CompareSum           = 0.0
    CompareCount         = 0
    CompareMax           = 0
    PortRegions          = 0
    PortMiB              = 0
    PortPlaced           = 0
    StutterCount         = 0
    BlackScreenEvents    = 0
    WhiteScreenEvents    = 0
    FreezeEvents         = 0
    UserBookmarks        = 0
    LastFrameHash        = ''
    SameHashHits         = 0
    BlackStreak          = 0
    WhiteStreak          = 0
    LastF8At             = [DateTime]::MinValue
    LastGpuSampleAt      = [DateTime]::MinValue
    LastScreenSampleAt   = [DateTime]::MinValue
    LatestFpsText        = '--'
    LatestCpuPrepText    = '--'
    LatestGpuText        = 'VRAM: --'
    LatestStatus         = 'Waiting for victory.exe...'
}

# Categorized issue counters & recent samples
$issueCounts = [ordered]@{
    ShaderOrPipelineStall = 0
    TextureOrMaterialLag  = 0
    VramOrSharedSpill     = 0
    OutOfMemoryOrAlloc    = 0
    DroppedDrawOrDesc     = 0
    DeviceLostOrTdr       = 0
    BlackScreen           = 0
    WhiteWashout          = 0
    FrozenFrame           = 0
    UserBookmark          = 0
}
$events = New-Object System.Collections.ArrayList
$recentAlerts = New-Object System.Collections.Generic.List[string]
$logErrorSamples = New-Object System.Collections.Generic.HashSet[string]
$fpsSamples = New-Object System.Collections.Generic.List[double]
$lastLogLines = New-Object System.Collections.Generic.Queue[string]
$script:trackedProc = $null

function Add-Event([string]$Category, [string]$Severity, [string]$Detail, [string]$Screenshot = '') {
    $ts = (Get-Date).ToString('HH:mm:ss')
    if ($issueCounts.Contains($Category)) { $issueCounts[$Category]++ }
    if ($events.Count -lt 500) {
        [void]$events.Add([pscustomobject]@{
            Time       = $ts
            Category   = $Category
            Severity   = $Severity
            Detail     = $Detail
            Screenshot = $Screenshot
        })
    }
    $line = "[$ts] $Category`: $Detail"
    if ($line.Length -gt 84) { $line = $line.Substring(0, 81) + '...' }
    $recentAlerts.Add($line)
    while ($recentAlerts.Count -gt 5) { $recentAlerts.RemoveAt(0) }
}

function Get-ExitCodeDescription([uint32]$u) {
    switch ($u) {
        0x00000000 { return 'Normal Exit' }
        0xC0000005 { return 'ACCESS_VIOLATION (Memory read/write fault)' }
        0xC0000409 { return 'STATUS_STACK_BUFFER_OVERRUN / Fast-Fail (e.g. Streamline/CRT abort)' }
        0xC00000FD { return 'STACK_OVERFLOW' }
        0xC000001D { return 'ILLEGAL_INSTRUCTION' }
        0xC000013A { return 'CONTROL_C_EXIT (Terminated by Ctrl+C / Console close)' }
        0x80000003 { return 'BREAKPOINT / Debug trap' }
        0x887A0005 { return 'DXGI_ERROR_DEVICE_REMOVED' }
        0x887A0006 { return 'DXGI_ERROR_DEVICE_HUNG (TDR)' }
        default    { return 'Non-zero exit / crash' }
    }
}

function Capture-ExitStatus {
    if (-not $script:trackedProc) { return }
    try {
        $script:trackedProc.Refresh()
        if ($script:trackedProc.HasExited) {
            $rawU = [uint32]0
            $gotCode = $false
            if ($null -ne $script:trackedProc.ExitCode) {
                $rawU = [uint32]([int64]$script:trackedProc.ExitCode -band 0xFFFFFFFF)
                $gotCode = $true
            } else {
                try {
                    if ([FoxMonitor.Win32]::GetExitCodeProcess($script:trackedProc.Handle, [ref]$rawU) -and $rawU -ne 259) {
                        $gotCode = $true
                    }
                } catch { }
            }
            if ($gotCode) {
                $state.ExitCode = $rawU
                $state.ExitCodeHex = ('0x{0:X8}' -f $rawU)
                $state.ExitSummary = Get-ExitCodeDescription $rawU
            }
        }
    } catch { }
}

function Get-GameWindowHandle {
    if (-not $script:trackedProc) { return [IntPtr]::Zero }
    try {
        $script:trackedProc.Refresh()
        if ($script:trackedProc.HasExited) { return [IntPtr]::Zero }
        if ($script:trackedProc.MainWindowHandle -ne [IntPtr]::Zero) {
            return $script:trackedProc.MainWindowHandle
        }
        # Re-query by PID once the game creates its D3D12 window after startup
        $refreshed = Get-Process -Id $script:trackedProc.Id -ErrorAction SilentlyContinue
        if ($refreshed -and $refreshed.MainWindowHandle -ne [IntPtr]::Zero) {
            $script:trackedProc = $refreshed
            return $refreshed.MainWindowHandle
        }
    } catch { }
    return [IntPtr]::Zero
}

function Get-NvidiaStats {
    if (-not $nvidiaSmiPath) { return $null }
    try {
        $out = & $nvidiaSmiPath --query-gpu=utilization.gpu,memory.used,memory.total,temperature.gpu --format=csv,noheader,nounits 2>$null | Select-Object -First 1
        if ($out -and $out -match '(\d+)\s*,\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)') {
            return [pscustomobject]@{
                GpuPct      = [int]$Matches[1]
                VramUsedMiB = [int]$Matches[2]
                VramTotMiB  = [int]$Matches[3]
                TempC       = [int]$Matches[4]
            }
        }
    } catch { }
    return $null
}

function Save-GameScreenshot([IntPtr]$hwnd, [string]$tag) {
    try {
        $rect = New-Object FoxMonitor.RECT
        if (-not [FoxMonitor.Win32]::GetWindowRect($hwnd, [ref]$rect)) { return '' }
        $w = $rect.Right - $rect.Left
        $h = $rect.Bottom - $rect.Top
        if ($w -lt 160 -or $h -lt 90) { return '' }
        New-Item -ItemType Directory -Force $shotsDir | Out-Null
        $file = Join-Path $shotsDir ("{0}-{1}.png" -f (Get-Date -Format 'HHmmss'), $tag)
        $bmp = New-Object Drawing.Bitmap($w, $h)
        $g = [Drawing.Graphics]::FromImage($bmp)
        try {
            $g.CopyFromScreen($rect.Left, $rect.Top, 0, 0, (New-Object Drawing.Size($w, $h)))
            $bmp.Save($file, [Drawing.Imaging.ImageFormat]::Png)
        } finally {
            $g.Dispose()
            $bmp.Dispose()
        }
        return (Split-Path -Leaf $file)
    } catch { return '' }
}

function Inspect-GameFrame([IntPtr]$hwnd) {
    try {
        # Skip normal loading screens / black cutscene fades (<= 5 draws/frame in window title)
        $winTitle = [FoxMonitor.Win32]::GetWindowTitle($hwnd)
        if ($winTitle -match '(\d+)\s+draws/frame') {
            $draws = [int]$Matches[1]
            if ($draws -le 16) {
                $state.BlackStreak = 0
                $state.SameHashHits = 0
                return
            }
        }
        $blackPct = 0.0
        $whitePct = 0.0
        $hash = ''
        $ok = [FoxMonitor.Win32]::SampleWindow32x18($hwnd, [ref]$blackPct, [ref]$whitePct, [ref]$hash)
        if (-not $ok) { return }

        # Black screen / massive black patch detection (2 consecutive samples => >= ScreenSampleSec continuous)
        if ($blackPct -ge 85.0) {
            $state.BlackStreak++
            if ($state.BlackStreak -eq 2) {
                $state.BlackScreenEvents++
                $shot = Save-GameScreenshot $hwnd 'black'
                Add-Event 'BlackScreen' 'HIGH' "Screen ${blackPct}% black for ${ScreenSampleSec}s+" $shot
            }
        } else { $state.BlackStreak = 0 }

        # White screen / milky washout detection
        if ($whitePct -ge 80.0) {
            $state.WhiteStreak++
            if ($state.WhiteStreak -eq 2) {
                $state.WhiteScreenEvents++
                $shot = Save-GameScreenshot $hwnd 'white'
                Add-Event 'WhiteWashout' 'HIGH' "Screen ${whitePct}% white/washed-out for ${ScreenSampleSec}s+" $shot
            }
        } else { $state.WhiteStreak = 0 }

        # Frozen frame detection (3 identical 32x18 luma grids => >= 2*ScreenSampleSec continuous)
        if ($hash -eq $state.LastFrameHash -and $blackPct -lt 98.0) {
            $state.SameHashHits++
            if ($state.SameHashHits -eq 3) {
                $state.FreezeEvents++
                $shot = Save-GameScreenshot $hwnd 'freeze'
                $freezeSec = $ScreenSampleSec * 2
                Add-Event 'FrozenFrame' 'HIGH' "Game image frozen for ${freezeSec}s+" $shot
            }
        } else {
            $state.LastFrameHash = $hash
            $state.SameHashHits = 0
        }
    } catch { }
}

function Tail-VictoryLog {
    if (-not (Test-Path -LiteralPath $LogDir)) { return }
    # Only attach to logs updated during the current monitor session.
    $cutoff = $monitorStartTime.AddSeconds(-5)
    $newest = Get-ChildItem -LiteralPath $LogDir -Filter '*.log' -File -ErrorAction SilentlyContinue |
        Where-Object { $_.LastWriteTime -ge $cutoff } |
        Sort-Object LastWriteTime -Descending | Select-Object -First 1
    if (-not $newest) { return }
    if ($state.ActiveLogFile -ne $newest.FullName) {
        $state.ActiveLogFile = $newest.FullName
        # If attaching to a log that was already created before the monitor started, tail from the end
        # instead of replaying old startup history under the current timestamp.
        if ($newest.CreationTime -lt $monitorStartTime.AddSeconds(-10)) {
            $state.LogOffset = [long]$newest.Length
        } else {
            $state.LogOffset = [long]0
        }
    }
    try {
        $fs = [IO.File]::Open($state.ActiveLogFile, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)
        try {
            if ($fs.Length -le $state.LogOffset) { return }
            [void]$fs.Seek($state.LogOffset, [IO.SeekOrigin]::Begin)
            $sr = New-Object IO.StreamReader($fs)
            $chunk = $sr.ReadToEnd()
            $state.LogOffset = $fs.Position
        } finally { $fs.Dispose() }

        foreach ($line in ($chunk -split "`r?`n")) {
            if (-not $line) { continue }
            $clean = [regex]::Replace($line, $ansiRegex, '').Trim()
            if (-not $clean) { continue }

            $lastLogLines.Enqueue($clean)
            while ($lastLogLines.Count -gt 20) { [void]$lastLogLines.Dequeue() }

            # Exact foxhound host.rs frame line:
            # "{fps:.1} fps, {ms:.1} ms/frame ({cpu:.1} preparing: copies ...), ... dropped N without a host pipeline"
            if ($clean -match '(\d+(?:\.\d+)?)\s*fps,\s*(\d+(?:\.\d+)?)\s*ms/frame(?:\s*\((\d+(?:\.\d+)?)\s*preparing)?') {
                $fps = [double]$Matches[1]
                $ms = [double]$Matches[2]
                if ($fps -gt 0.5 -and $fps -lt 500) {
                    $state.FpsSum += $fps
                    $state.FpsCount++
                    if ($fpsSamples.Count -lt 20000) { [void]$fpsSamples.Add($fps) }
                    if ($fps -lt $state.MinFps) { $state.MinFps = $fps }
                    $state.LatestFpsText = "{0:N1} FPS" -f $fps
                    if ($fps -lt 18.0) { $state.StutterCount++ }
                }
                if ($ms -gt $state.MaxFrameMs -and $ms -lt 30000) { $state.MaxFrameMs = $ms }
                if ($ms -ge 65.0) { $state.StutterCount++ }
                if ($Matches[3]) {
                    $cpuPrep = [double]$Matches[3]
                    if ($cpuPrep -ge 0.0 -and $cpuPrep -lt 30000) {
                        $state.CpuPrepSum += $cpuPrep
                        $state.CpuPrepCount++
                        $state.LatestCpuPrepText = "{0:N1}ms" -f $cpuPrep
                    }
                }
                if ($clean -match '(\d+)\s+draws/frame') {
                    $df = [int]$Matches[1]
                    if ($fps -gt 0.5 -and $fps -lt 500 -and $df -gt 16) {
                        if ($df -lt 4000) {
                            $state.LightFpsSum += $fps
                            $state.LightFpsCount++
                            if ($fps -gt $state.LightFpsMax) { $state.LightFpsMax = $fps }
                        } elseif ($df -le 7000) {
                            $state.MedFpsSum += $fps
                            $state.MedFpsCount++
                        } else {
                            $state.HeavyFpsSum += $fps
                            $state.HeavyFpsCount++
                            if ($fps -lt $state.HeavyFpsMin) { $state.HeavyFpsMin = $fps }
                        }
                    }
                }
                if ($clean -match 'dropped\s+(\d+)\s+without a host pipeline') {
                    $dropN = [int]$Matches[1]
                    if ($dropN -gt $state.MaxDroppedNoPipeline) { $state.MaxDroppedNoPipeline = $dropN }
                }
                continue
            } elseif ($clean -match 'frame_ms=(\d+(?:\.\d+)?)') {
                $ms = [double]$Matches[1]
                if ($ms -gt $state.MaxFrameMs -and $ms -lt 30000) { $state.MaxFrameMs = $ms }
                if ($ms -ge 65.0) { $state.StutterCount++ }
            }

            # Track submitting thread, present wait, GPU compare passes, and Zero-Shadow hit stats
            if ($clean -match 'that thread worked\s+(\d+(?:\.\d+)?)\s+ms') {
                $sm = [double]$Matches[1]
                $state.SubmitMsSum += $sm
                $state.SubmitMsCount++
                if ($sm -gt $state.SubmitMsMax) { $state.SubmitMsMax = $sm }
                if ($clean -match '(\d+(?:\.\d+)?)\s+ms at presents') {
                    $pw = [double]$Matches[1]
                    $state.PresentWaitSum += $pw
                    $state.PresentWaitCount++
                    if ($pw -gt $state.PresentWaitMax) { $state.PresentWaitMax = $pw }
                }
            } elseif ($clean -match ',\s*(\d+)\s+compare passes;') {
                $cp = [int]$Matches[1]
                $state.CompareSum += $cp
                $state.CompareCount++
                if ($cp -gt $state.CompareMax) { $state.CompareMax = $cp }
            } elseif ($clean -match 'renderer port 1[^:]*:\s*(\d+)\s+regions[^(]*\((\d+)\s+MB\),\s*(\d+)\s+title buffers') {
                $state.PortRegions = [int]$Matches[1]
                $state.PortMiB = [int]$Matches[2]
                $state.PortPlaced = [int]$Matches[3]
            }

            $isWarnOrErr = $clean -match '\s(WARN|ERROR)\s'

            # 1. Real GPU device loss / hang / page fault (never match INFO victory_gpu::tdr config line)
            if ($clean -match 'DXGI_ERROR_DEVICE_REMOVED|DXGI_ERROR_DEVICE_HUNG|device removed|device lost|GPU hang|page fault') {
                Add-Event 'DeviceLostOrTdr' 'CRITICAL' $clean
                continue
            }

            # 2. VRAM pressure / shared-memory spill / OS budget drop
            if ($clean -match 'VRAM pressure|shared-memory spill|system changed the budget') {
                Add-Event 'VramOrSharedSpill' 'WARN' $clean
                continue
            }

            # 3. Sparse tile heap exhaustion (only alert when cumulative counter actually rises)
            if ($clean -match '(\d+)\s+uploads left a held level without memory') {
                $noHeapN = [int]$Matches[1]
                if ($noHeapN -gt $state.LastTileNoHeapCount) {
                    $delta = $noHeapN - $state.LastTileNoHeapCount
                    $state.LastTileNoHeapCount = $noHeapN
                    Add-Event 'OutOfMemoryOrAlloc' 'HIGH' "Sparse tile pool short of memory (+$delta, total $noHeapN): $clean"
                }
                continue
            }

            # 4. Real OOM / allocation failure warnings & errors
            if ($isWarnOrErr -and $clean -match 'E_OUTOFMEMORY|no heap for|not resident|allocation_error|upload_refused') {
                Add-Event 'OutOfMemoryOrAlloc' 'HIGH' $clean
                continue
            }

            # 5. Real shader translation / Wave32 lowering / PSO stall warnings & errors
            if ($isWarnOrErr -and $clean -match 'shader does not translate|no wave32 lowering|pipeline.*refused|shader.*fail|compile.*stall|missing pipeline') {
                if ($logErrorSamples.Add($clean) -or $issueCounts.ShaderOrPipelineStall -lt 20) {
                    Add-Event 'ShaderOrPipelineStall' 'WARN' $clean
                } else { $issueCounts.ShaderOrPipelineStall++ }
                continue
            }

            # 6. Severe texture refresh hitch (> 200 ms/frame) or real texture failure warnings
            if ($clean -match 'texture refreshes per frame, all threads:\s*(\d+(?:\.\d+)?)\s*ms') {
                $texMs = [double]$Matches[1]
                if ($texMs -ge 200.0) {
                    Add-Event 'TextureOrMaterialLag' 'WARN' "Heavy texture refresh spike (${texMs} ms): $clean"
                }
                continue
            }
            if ($isWarnOrErr -and $clean -match 'levels stay empty|neutral\(\)|staging_deferred|no block of texture') {
                if ($logErrorSamples.Add($clean) -or $issueCounts.TextureOrMaterialLag -lt 20) {
                    Add-Event 'TextureOrMaterialLag' 'WARN' $clean
                } else { $issueCounts.TextureOrMaterialLag++ }
                continue
            }

            # 7. Descriptor exhaustion / dropped draw warnings
            if ($isWarnOrErr -and $clean -match 'descriptor.*exhaust|slot.*full|dropped draw') {
                Add-Event 'DroppedDrawOrDesc' 'HIGH' $clean
            }
        }
    } catch { }
}

function Write-FinalReport {
    # Final flush of log tail and process exit code before writing report
    Tail-VictoryLog
    Capture-ExitStatus

    $state.EndedAt = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss')
    if ($state.FpsCount -gt 0) { $avgFps = "{0:N1}" -f ($state.FpsSum / $state.FpsCount) } else { $avgFps = 'N/A' }
    if ($state.MinFps -lt 998.0) { $minFps = "{0:N1}" -f $state.MinFps } else { $minFps = 'N/A' }
    if ($state.CpuPrepCount -gt 0) { $avgCpuPrep = "{0:N1} ms" -f ($state.CpuPrepSum / $state.CpuPrepCount) } else { $avgCpuPrep = 'N/A' }

    $low1Fps = 'N/A'
    $p10Fps = 'N/A'
    if ($fpsSamples.Count -gt 0) {
        $sorted = $fpsSamples.ToArray()
        [Array]::Sort($sorted)
        $n = $sorted.Length
        $low1Count = [math]::Max(1, [int][math]::Ceiling($n * 0.01))
        $low1Sum = 0.0
        for ($i = 0; $i -lt $low1Count; $i++) { $low1Sum += $sorted[$i] }
        $low1Fps = "{0:N1}" -f ($low1Sum / $low1Count)
        $p10Idx = [math]::Min($n - 1, [int][math]::Floor($n * 0.10))
        $p10Fps = "{0:N1}" -f $sorted[$p10Idx]
    }

    if ($null -ne $state.ExitCode) {
        $exitLine = "$($state.ExitCodeHex) ($($state.ExitSummary))"
    } elseif ($state.StoppedByF9) {
        $exitLine = 'Stopped early via F9 (victory.exe still running)'
    } elseif ($state.GameSeen) {
        $exitLine = 'Exited (ExitCode unavailable from process handle)'
    } else {
        $exitLine = 'victory.exe was not observed during this session'
    }

    $md = New-Object System.Collections.Generic.List[string]
    $md.Add("# Foxhound / VIctory 实机监控诊断报告")
    $md.Add("")
    $md.Add("- **监控时间**: $($state.StartedAt) ~ $($state.EndedAt) (采样 $($state.Samples) 次)")
    $md.Add("- **硬件与系统**: $($envInfo.GpuName) (Driver $($envInfo.DriverVersion)) | $($envInfo.OsVersion)")
    $md.Add("- **进程退出码**: ``$exitLine``")
    $md.Add("- **日志文件**: ``$($state.ActiveLogFile)``")
    $md.Add("- **截图目录**: ``$shotsDir``")
    $md.Add("")
    $md.Add("## 1. 核心性能与资源峰值")
    $md.Add("| 指标 | 实测值 |")
    $md.Add("| :--- | :--- |")
    $md.Add("| 平均 / P10 / 1% Low / 最低 FPS (日志) | $avgFps / $p10Fps / $low1Fps / $minFps |")
    $md.Add("| 平均 CPU Preparing 耗时 | $avgCpuPrep |")
    $md.Add("| 最大单帧耗时 / 卡顿次数 | $([math]::Round($state.MaxFrameMs, 1)) ms / $($state.StutterCount) 次 |")
    $md.Add("| 无 Host Pipeline 最大单帧丢绘制 | $($state.MaxDroppedNoPipeline) draws |")
    $md.Add("| 显卡 VRAM 峰值 / 总量 | $($state.PeakVramMiB) MiB / $($state.TotalVramMiB) MiB |")
    $md.Add("| 最高 GPU 温度 | $($state.MaxGpuTempC) C |")
    $md.Add("| victory.exe 峰值物理内存 / 提交内存 | $($state.PeakRamMiB) MiB / $($state.PeakCommitMiB) MiB |")
    if ($state.LightFpsCount -gt 0) { $lightStr = "{0:N1} avg / {1:N1} max ({2} 采样)" -f ($state.LightFpsSum / $state.LightFpsCount), $state.LightFpsMax, $state.LightFpsCount } else { $lightStr = 'N/A' }
    if ($state.MedFpsCount -gt 0) { $medStr = "{0:N1} avg ({1} 采样)" -f ($state.MedFpsSum / $state.MedFpsCount), $state.MedFpsCount } else { $medStr = 'N/A' }
    if ($state.HeavyFpsCount -gt 0) { $heavyStr = "{0:N1} avg / {1:N1} min ({2} 采样)" -f ($state.HeavyFpsSum / $state.HeavyFpsCount), $state.HeavyFpsMin, $state.HeavyFpsCount } else { $heavyStr = 'N/A' }
    if ($state.SubmitMsCount -gt 0) { $subStr = "{0:N1} ms avg / {1:N1} ms max" -f ($state.SubmitMsSum / $state.SubmitMsCount), $state.SubmitMsMax } else { $subStr = 'N/A' }
    if ($state.PresentWaitCount -gt 0) { $pwStr = "{0:N1} ms avg / {1:N1} ms max" -f ($state.PresentWaitSum / $state.PresentWaitCount), $state.PresentWaitMax } else { $pwStr = 'N/A' }
    if ($state.CompareCount -gt 0) { $cmpStr = "{0:N0} avg / {1} max" -f ($state.CompareSum / $state.CompareCount), $state.CompareMax } else { $cmpStr = 'N/A' }
    $md.Add("| 轻场景 (<4k draws) FPS | $lightStr |")
    $md.Add("| 中等场景 (4k-7k draws) FPS | $medStr |")
    $md.Add("| 重场景 (>7k draws) FPS | $heavyStr |")
    $md.Add("| 提交线程耗时 (queue::behind) | $subStr |")
    $md.Add("| 主线程 Present 等待耗时 | $pwStr |")
    $md.Add("| GPU Compare Passes / 帧 | $cmpStr |")
    $md.Add("| Zero-Shadow 挂载 (32/64-bit) | $($state.PortRegions) regions / $($state.PortMiB) MB / $($state.PortPlaced) buffers |")
    $md.Add("")
    $md.Add("## 2. 自动捕获的真实异常汇总")
    $md.Add("| 问题类别 | 次数 |")
    $md.Add("| :--- | :--- |")
    foreach ($k in $issueCounts.Keys) {
        $md.Add("| $k | $($issueCounts[$k]) |")
    }
    $md.Add("")
    $md.Add("## 3. 具体异常时间线（供发给 AI 直接定位修复）")
    if ($events.Count -eq 0) {
        $md.Add("- 本次会话未检测到明显异常事件。")
    } else {
        foreach ($ev in $events) {
            if ($ev.Screenshot) { $shotNote = " [截图: $($ev.Screenshot)]" } else { $shotNote = '' }
            $md.Add("- ``[$($ev.Time)]`` **[$($ev.Severity)] $($ev.Category)**: $($ev.Detail)$shotNote")
        }
    }
    $md.Add("")
    $md.Add("## 4. 退出前最后 15 行日志快照")
    $tailArr = $lastLogLines.ToArray()
    if ($tailArr.Length -eq 0) {
        $md.Add("- 本次会话未捕获到新日志行。")
    } else {
        $startIdx = [math]::Max(0, $tailArr.Length - 15)
        $md.Add('```text')
        for ($i = $startIdx; $i -lt $tailArr.Length; $i++) {
            $md.Add($tailArr[$i])
        }
        $md.Add('```')
    }

    [IO.File]::WriteAllLines($reportMd, $md, (New-Object System.Text.UTF8Encoding($false)))
    $payload = [ordered]@{
        Environment = $envInfo
        Summary     = $state
        FpsStats    = [ordered]@{ Avg = $avgFps; P10 = $p10Fps; Low1 = $low1Fps; Min = $minFps; AvgCpuPrep = $avgCpuPrep }
        IssueCounts = $issueCounts
        Events      = $events
        LogTail     = $tailArr
    }
    $payload | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $reportJson -Encoding UTF8
}

# ---------- Build Transparent Click-Through Overlay Window ----------
$form = New-Object Windows.Forms.Form
$form.FormBorderStyle = 'None'
$form.ShowInTaskbar = $false
$form.TopMost = $true
$form.StartPosition = 'Manual'
$form.BackColor = [Drawing.Color]::FromArgb(14, 16, 20)
$form.Opacity = $Opacity
$form.Size = New-Object Drawing.Size(440, 178)

$work = [Windows.Forms.Screen]::PrimaryScreen.Bounds
$pad = 14
$pos = switch ($Corner) {
    'TopRight'    { New-Object Drawing.Point(($work.Width - $form.Width - $pad), $pad) }
    'BottomLeft'  { New-Object Drawing.Point($pad, ($work.Height - $form.Height - $pad)) }
    'BottomRight' { New-Object Drawing.Point(($work.Width - $form.Width - $pad), ($work.Height - $form.Height - $pad)) }
    default       { New-Object Drawing.Point($pad, $pad) }
}
$form.Location = $pos

$lblHeader = New-Object Windows.Forms.Label -Property @{
    Location  = '10,8'; Size = '420,20'
    Font      = New-Object Drawing.Font('Consolas', 9.5, [Drawing.FontStyle]::Bold)
    ForeColor = [Drawing.Color]::FromArgb(120, 225, 255)
    Text      = 'FOXHOUND TELEMETRY | F8: Mark Glitch | F9: Stop & Save'
}
$lblMetrics = New-Object Windows.Forms.Label -Property @{
    Location  = '10,30'; Size = '420,38'
    Font      = New-Object Drawing.Font('Consolas', 9)
    ForeColor = [Drawing.Color]::FromArgb(235, 238, 242)
    Text      = 'Waiting for victory.exe...'
}
$lblAlerts = New-Object Windows.Forms.Label -Property @{
    Location  = '10,72'; Size = '420,98'
    Font      = New-Object Drawing.Font('Consolas', 8.2)
    ForeColor = [Drawing.Color]::FromArgb(255, 196, 110)
    Text      = 'Issues: none detected yet.'
}
$form.Controls.AddRange(@($lblHeader, $lblMetrics, $lblAlerts))

$form.Add_Shown({
    # Apply WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE (click-through, no focus steal)
    $ex = [FoxMonitor.Win32]::GetWindowLong($form.Handle, [FoxMonitor.Win32]::GWL_EXSTYLE)
    $newEx = $ex -bor [FoxMonitor.Win32]::WS_EX_LAYERED -bor [FoxMonitor.Win32]::WS_EX_TRANSPARENT -bor [FoxMonitor.Win32]::WS_EX_TOPMOST -bor [FoxMonitor.Win32]::WS_EX_TOOLWINDOW -bor [FoxMonitor.Win32]::WS_EX_NOACTIVATE
    [void][FoxMonitor.Win32]::SetWindowLong($form.Handle, [FoxMonitor.Win32]::GWL_EXSTYLE, $newEx)
    # Exclude the overlay itself from screen captures (F8 screenshots & 32x18 black/white/freeze grid)
    [void][FoxMonitor.Win32]::SetWindowDisplayAffinity($form.Handle, [FoxMonitor.Win32]::WDA_EXCLUDEFROMCAPTURE)
})

# Clear any pre-existing key latches before starting the 100 ms hotkey poller
[void][FoxMonitor.Win32]::GetAsyncKeyState(0x77)
[void][FoxMonitor.Win32]::GetAsyncKeyState(0x78)

$hotkeyTimer = New-Object Windows.Forms.Timer
$hotkeyTimer.Interval = 100
$hotkeyTimer.Add_Tick({
    $f8State = [FoxMonitor.Win32]::GetAsyncKeyState(0x77)
    $f9State = [FoxMonitor.Win32]::GetAsyncKeyState(0x78)
    $now = Get-Date

    # Bit 0x0001 catches brief taps between ticks; 400 ms cooldown prevents repeat spam while held
    if ((($f8State -band 0x0001) -ne 0 -or ($f8State -band 0x8000) -ne 0) -and ($now - $state.LastF8At).TotalMilliseconds -ge 400) {
        $state.LastF8At = $now
        $state.UserBookmarks++
        $hwnd = Get-GameWindowHandle
        if ($hwnd -ne [IntPtr]::Zero) { $shot = Save-GameScreenshot $hwnd 'user-mark' } else { $shot = '' }
        Add-Event 'UserBookmark' 'MARK' "Player marked visual/perf issue (FPS=$($state.LatestFpsText), CPU=$($state.LatestCpuPrepText), $($state.LatestGpuText))" $shot
    }

    if (($f9State -band 0x0001) -ne 0 -or ($f9State -band 0x8000) -ne 0) {
        $state.StoppedByF9 = $true
        $hotkeyTimer.Stop()
        $timer.Stop()
        $form.Close()
    }
})

$timer = New-Object Windows.Forms.Timer
$timer.Interval = $SampleMs
$timer.Add_Tick({
    $now = Get-Date
    $state.Samples++

    # Sample NVIDIA GPU telemetry at GpuSampleSec cadence (default 2s) using cached nvidia-smi path
    if (($now - $state.LastGpuSampleAt).TotalSeconds -ge $GpuSampleSec) {
        $state.LastGpuSampleAt = $now
        $gpu = Get-NvidiaStats
        if ($gpu) {
            if ($gpu.VramUsedMiB -gt $state.PeakVramMiB) { $state.PeakVramMiB = $gpu.VramUsedMiB }
            $state.TotalVramMiB = $gpu.VramTotMiB
            if ($gpu.TempC -gt $state.MaxGpuTempC) { $state.MaxGpuTempC = $gpu.TempC }
            $state.LatestGpuText = "GPU $($gpu.GpuPct)% | VRAM $($gpu.VramUsedMiB)/$($gpu.VramTotMiB)MB | $($gpu.TempC)C"
        }
    }

    # Track victory.exe process handle so ExitCode can be captured reliably on crash or normal exit
    if ($script:trackedProc) {
        try {
            $script:trackedProc.Refresh()
            if ($script:trackedProc.HasExited) {
                Capture-ExitStatus
                $state.GameExited = $true
                $hotkeyTimer.Stop()
                $timer.Stop()
                $form.Close()
                return
            }
        } catch {
            $script:trackedProc = $null
        }
    }
    if (-not $script:trackedProc) {
        $found = Get-Process -Name 'victory' -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($found) {
            $script:trackedProc = $found
            $state.GameSeen = $true
            $state.GamePid = $found.Id
        } elseif ($state.GameSeen) {
            $state.GameExited = $true
            $hotkeyTimer.Stop()
            $timer.Stop()
            $form.Close()
            return
        }
    }

    if ($script:trackedProc) {
        $ramMiB = [math]::Round($script:trackedProc.WorkingSet64 / 1MB)
        $commitMiB = [math]::Round($script:trackedProc.PrivateMemorySize64 / 1MB)
        if ($ramMiB -gt $state.PeakRamMiB) { $state.PeakRamMiB = $ramMiB }
        if ($commitMiB -gt $state.PeakCommitMiB) { $state.PeakCommitMiB = $commitMiB }
        $state.LatestStatus = "FPS: $($state.LatestFpsText) (Prep $($state.LatestCpuPrepText)) | RAM: ${ramMiB}MB (Commit ${commitMiB}MB)`n$($state.LatestGpuText)"

        if (($now - $state.LastScreenSampleAt).TotalSeconds -ge $ScreenSampleSec) {
            $hwnd = Get-GameWindowHandle
            if ($hwnd -ne [IntPtr]::Zero) {
                $state.LastScreenSampleAt = $now
                Inspect-GameFrame $hwnd
            }
        }
    } else {
        $state.LatestStatus = "Waiting for victory.exe...`n$($state.LatestGpuText)"
    }

    Tail-VictoryLog

    # Show current GTA5 keyboard/mouse control mode from gameinput.rs (OnFoot / Driving / Flying)
    $modeBadge = ''
    try {
        $modeFile = Join-Path $env:LOCALAPPDATA 'victory\input-mode.txt'
        if (Test-Path -LiteralPath $modeFile) {
            $rawMode = ([IO.File]::ReadAllText($modeFile)).Trim()
            if ($rawMode) {
                $parts = $rawMode -split '\|'
                $modeCn = switch ($parts[0]) {
                    'Driving' { 'Driving(F6)' }
                    'Flying'  { 'Flying(F7)' }
                    default   { 'OnFoot(F5)' }
                }
                $curTag = if ($parts.Count -ge 2 -and $parts[1] -eq 'free') { ' [CursorFree]' } else { '' }
                $modeBadge = " | Input:$modeCn$curTag"
            }
        }
    } catch { }
    $lblHeader.Text = "FOXHOUND | F8:Mark F9:Stop$modeBadge"

    $lblMetrics.Text = $state.LatestStatus
    $totalIssues = 0
    foreach ($v in $issueCounts.Values) { $totalIssues += $v }
    if ($recentAlerts.Count -gt 0) {
        $lblAlerts.Text = "Issues ($totalIssues):`n" + ($recentAlerts -join "`n")
    } else {
        $lblAlerts.Text = "Issues: 0 | Black:$($issueCounts.BlackScreen) White:$($issueCounts.WhiteWashout) Freeze:$($issueCounts.FrozenFrame) Spill:$($issueCounts.VramOrSharedSpill)"
    }
})

try {
    $hotkeyTimer.Start()
    $timer.Start()
    [void]$form.ShowDialog()
} finally {
    $hotkeyTimer.Stop()
    $hotkeyTimer.Dispose()
    $timer.Stop()
    $timer.Dispose()
    Write-FinalReport
    try { $instanceMutex.ReleaseMutex() } catch { }
    $instanceMutex.Dispose()
    Write-Host "[Foxhound Monitor] Diagnostic report saved to: $reportMd"
    if (Test-Path -LiteralPath $OutDir) { Start-Process $OutDir }
}
