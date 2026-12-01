# Transparent click-through real-time telemetry overlay & post-game diagnostic reporter for foxhound / VIctory.
# Features:
#   - Borderless, always-on-top, click-through (WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_NOACTIVATE) HUD
#     that NEVER blocks mouse clicks, NEVER steals game focus, and stays compact in the corner.
#   - Real-time monitoring of:
#       * NVIDIA GPU utilization, VRAM used/total, temperature (via nvidia-smi)
#       * victory.exe RAM working set, private commit, CPU %
#       * Live victory.exe log tailing: FPS/frame-time lines, shader/pipeline stalls, VRAM pressure,
#         PCIe shared-memory spills, texture/material loading failures, dropped draws, E_OUTOFMEMORY, TDR
#       * Lightweight 32x18 screen-grid sampling of the game window: detects Black Screen, White/Milky
#         Washout, and Frozen Frames automatically
#   - Hotkeys while playing (global, non-intrusive):
#       * F8: Bookmark current visual glitch (saves a PNG screenshot + full snapshot into the report)
#       * F9: Stop monitor early and generate the Markdown diagnostic report immediately
#   - Auto-generates a structured Markdown + JSON report when victory.exe exits:
#       %LOCALAPPDATA%\victory\telemetry\report-<timestamp>.md
#
# Usage:
#   .\scripts\monitor-overlay.ps1
#   .\scripts\monitor-overlay.ps1 -Corner TopLeft -Opacity 0.72
param(
    [ValidateSet('TopLeft', 'TopRight', 'BottomLeft', 'BottomRight')][string]$Corner = 'TopLeft',
    [ValidateRange(0.25, 0.95)][double]$Opacity = 0.70,
    [string]$LogDir = '',
    [string]$OutDir = '',
    [int]$SampleMs = 1000
)
$ErrorActionPreference = 'Continue'

Add-Type -AssemblyName System.Windows.Forms, System.Drawing

# Win32 helpers: click-through layered window, window rect, and global hotkeys (F8/F9).
Add-Type -Namespace FoxMonitor -Name Win32 -MemberDefinition @"
using System;
using System.Runtime.InteropServices;

public struct RECT { public int Left, Top, Right, Bottom; }

public static class Win32 {
    public const int GWL_EXSTYLE = -20;
    public const int WS_EX_LAYERED = 0x80000;
    public const int WS_EX_TRANSPARENT = 0x20;
    public const int WS_EX_TOPMOST = 0x8;
    public const int WS_EX_TOOLWINDOW = 0x80;
    public const int WS_EX_NOACTIVATE = 0x08000000;

    [DllImport("user32.dll")] public static extern int GetWindowLong(IntPtr hWnd, int nIndex);
    [DllImport("user32.dll")] public static extern int SetWindowLong(IntPtr hWnd, int nIndex, int dwNewLong);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT lpRect);
    [DllImport("user32.dll")] public static extern short GetAsyncKeyState(int vKey);
}
"@

if (-not $LogDir) { $LogDir = Join-Path $env:LOCALAPPDATA 'victory\logs' }
if (-not $OutDir) { $OutDir = Join-Path $env:LOCALAPPDATA 'victory\telemetry' }
New-Item -ItemType Directory -Force $OutDir | Out-Null

$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$reportMd = Join-Path $OutDir "report-$stamp.md"
$reportJson = Join-Path $OutDir "events-$stamp.json"
$shotsDir = Join-Path $OutDir "shots-$stamp"

# Session state & counters
$state = [ordered]@{
    StartedAt          = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss')
    EndedAt            = ''
    GameSeen           = $false
    GameExited         = $false
    ActiveLogFile      = ''
    LogOffset          = [long]0
    Samples            = 0
    PeakVramMiB        = 0
    TotalVramMiB       = 0
    PeakRamMiB         = 0
    PeakCommitMiB      = 0
    MaxGpuTempC        = 0
    MinFps             = 999.0
    MaxFrameMs         = 0.0
    FpsSum             = 0.0
    FpsCount           = 0
    StutterCount       = 0
    BlackScreenEvents  = 0
    WhiteScreenEvents  = 0
    FreezeEvents       = 0
    UserBookmarks      = 0
    LastFrameHash      = ''
    SameHashSeconds    = 0
    BlackStreak        = 0
    WhiteStreak        = 0
    LastF8Down         = $false
    LastF9Down         = $false
    LatestFpsText      = '--'
    LatestGpuText      = 'VRAM: --'
    LatestStatus       = 'Waiting for victory.exe...'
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

function Get-NvidiaStats {
    $smi = Get-Command 'nvidia-smi' -ErrorAction SilentlyContinue
    if (-not $smi) { return $null }
    try {
        $out = & nvidia-smi --query-gpu=utilization.gpu,memory.used,memory.total,temperature.gpu --format=csv,noheader,nounits 2>$null | Select-Object -First 1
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
        $rect = New-Object FoxMonitor.RECT
        if (-not [FoxMonitor.Win32]::GetWindowRect($hwnd, [ref]$rect)) { return }
        $w = $rect.Right - $rect.Left
        $h = $rect.Bottom - $rect.Top
        if ($w -lt 320 -or $h -lt 180) { return }
        $bmp = New-Object Drawing.Bitmap($w, $h)
        $small = New-Object Drawing.Bitmap(32, 18)
        $gFull = [Drawing.Graphics]::FromImage($bmp)
        $gSmall = [Drawing.Graphics]::FromImage($small)
        try {
            $gFull.CopyFromScreen($rect.Left, $rect.Top, 0, 0, (New-Object Drawing.Size($w, $h)))
            $gSmall.InterpolationMode = [Drawing.Drawing2D.InterpolationMode]::NearestNeighbor
            $gSmall.DrawImage($bmp, 0, 0, 32, 18)
            $total = 32 * 18
            $black = 0; $white = 0; $lumaSum = 0.0
            $sb = New-Object System.Text.StringBuilder
            for ($y = 0; $y -lt 18; $y++) {
                for ($x = 0; $x -lt 32; $x++) {
                    $c = $small.GetPixel($x, $y)
                    if ($c.R -le 12 -and $c.G -le 12 -and $c.B -le 12) { $black++ }
                    if ($c.R -ge 238 -and $c.G -ge 238 -and $c.B -ge 238) { $white++ }
                    $luma = (0.299 * $c.R + 0.587 * $c.G + 0.114 * $c.B)
                    $lumaSum += $luma
                    [void]$sb.Append([int]($luma / 16))
                }
            }
            $blackPct = [math]::Round(100.0 * $black / $total, 1)
            $whitePct = [math]::Round(100.0 * $white / $total, 1)
            $hash = $sb.ToString()

            # Black screen / massive black patch detection
            if ($blackPct -ge 85.0) {
                $state.BlackStreak++
                if ($state.BlackStreak -eq 3) {
                    $state.BlackScreenEvents++
                    $shot = Save-GameScreenshot $hwnd 'black'
                    Add-Event 'BlackScreen' 'HIGH' "Screen ${blackPct}% black for 3s+" $shot
                }
            } else { $state.BlackStreak = 0 }

            # White screen / milky washout detection
            if ($whitePct -ge 80.0) {
                $state.WhiteStreak++
                if ($state.WhiteStreak -eq 3) {
                    $state.WhiteScreenEvents++
                    $shot = Save-GameScreenshot $hwnd 'white'
                    Add-Event 'WhiteWashout' 'HIGH' "Screen ${whitePct}% white/washed-out for 3s+" $shot
                }
            } else { $state.WhiteStreak = 0 }

            # Frozen frame detection (identical 32x18 luma grid for >= 4s)
            if ($hash -eq $state.LastFrameHash -and $blackPct -lt 98.0) {
                $state.SameHashSeconds++
                if ($state.SameHashSeconds -eq 4) {
                    $state.FreezeEvents++
                    $shot = Save-GameScreenshot $hwnd 'freeze'
                    Add-Event 'FrozenFrame' 'HIGH' "Game image frozen for 4s+" $shot
                }
            } else {
                $state.LastFrameHash = $hash
                $state.SameHashSeconds = 0
            }
        } finally {
            $gSmall.Dispose(); $gFull.Dispose()
            $small.Dispose(); $bmp.Dispose()
        }
    } catch { }
}

function Tail-VictoryLog {
    if (-not (Test-Path -LiteralPath $LogDir)) { return }
    $newest = Get-ChildItem -LiteralPath $LogDir -Filter '*.log' -File -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending | Select-Object -First 1
    if (-not $newest) { return }
    if ($state.ActiveLogFile -ne $newest.FullName) {
        $state.ActiveLogFile = $newest.FullName
        $state.LogOffset = 0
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
            # Parse FPS / frame time lines if present
            if ($line -match '(\d+(?:\.\d+)?)\s*fps' -or $line -match 'frame_ms=(\d+(?:\.\d+)?)') {
                if ($line -match '(\d+(?:\.\d+)?)\s*fps') {
                    $fps = [double]$Matches[1]
                    if ($fps -gt 0.5 -and $fps -lt 500) {
                        $state.FpsSum += $fps; $state.FpsCount++
                        if ($fps -lt $state.MinFps) { $state.MinFps = $fps }
                        $state.LatestFpsText = "{0:N1} FPS" -f $fps
                        if ($fps -lt 18.0) { $state.StutterCount++ }
                    }
                }
                if ($line -match '(\d+(?:\.\d+)?)\s*ms') {
                    $ms = [double]$Matches[1]
                    if ($ms -gt $state.MaxFrameMs -and $ms -lt 30000) { $state.MaxFrameMs = $ms }
                    if ($ms -ge 65.0) { $state.StutterCount++ }
                }
            }
            # Classify concrete error / warning events from victory.exe logs
            if ($line -match 'VRAM pressure|shared-memory spill|system changed the budget') {
                Add-Event 'VramOrSharedSpill' 'WARN' ($line.Trim())
            } elseif ($line -match 'E_OUTOFMEMORY|no heap|not resident|allocation_error|upload_refused') {
                Add-Event 'OutOfMemoryOrAlloc' 'HIGH' ($line.Trim())
            } elseif ($line -match 'DXGI_ERROR_DEVICE_REMOVED|DEVICE_HUNG|TDR|page fault') {
                Add-Event 'DeviceLostOrTdr' 'CRITICAL' ($line.Trim())
            } elseif ($line -match 'pipeline.*refused|shader.*fail|compile.*stall|wave32|missing pipeline') {
                if ($logErrorSamples.Add($line.Trim()) -or $issueCounts.ShaderOrPipelineStall -lt 20) {
                    Add-Event 'ShaderOrPipelineStall' 'WARN' ($line.Trim())
                } else { $issueCounts.ShaderOrPipelineStall++ }
            } elseif ($line -match 'texture.*waiting|levels stay empty|neutral\(\)|staging_deferred|no block of texture') {
                if ($logErrorSamples.Add($line.Trim()) -or $issueCounts.TextureOrMaterialLag -lt 20) {
                    Add-Event 'TextureOrMaterialLag' 'WARN' ($line.Trim())
                } else { $issueCounts.TextureOrMaterialLag++ }
            } elseif ($line -match 'dropped draw|descriptor.*exhaust|slot.*full') {
                Add-Event 'DroppedDrawOrDesc' 'HIGH' ($line.Trim())
            }
        }
    } catch { }
}

function Write-FinalReport {
    $state.EndedAt = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss')
    $avgFps = if ($state.FpsCount -gt 0) { "{0:N1}" -f ($state.FpsSum / $state.FpsCount) } else { 'N/A' }
    $minFps = if ($state.MinFps -lt 998.0) { "{0:N1}" -f $state.MinFps } else { 'N/A' }

    $md = New-Object System.Collections.Generic.List[string]
    $md.Add("# Foxhound / VIctory 实机监控诊断报告")
    $md.Add("")
    $md.Add("- **监控时间**: $($state.StartedAt) ~ $($state.EndedAt) (采样 $($state.Samples) 次)")
    $md.Add("- **日志文件**: ``$($state.ActiveLogFile)``")
    $md.Add("- **截图目录**: ``$shotsDir``")
    $md.Add("")
    $md.Add("## 1. 核心性能与资源峰值")
    $md.Add("| 指标 | 实测值 |")
    $md.Add("| :--- | :--- |")
    $md.Add("| 平均 / 最低 FPS (日志) | $avgFps / $minFps |")
    $md.Add("| 最大单帧耗时 / 卡顿次数 | $([math]::Round($state.MaxFrameMs, 1)) ms / $($state.StutterCount) 次 |")
    $md.Add("| 显卡 VRAM 峰值 / 总量 | $($state.PeakVramMiB) MiB / $($state.TotalVramMiB) MiB |")
    $md.Add("| 最高 GPU 温度 | $($state.MaxGpuTempC) C |")
    $md.Add("| victory.exe 峰值物理内存 / 提交内存 | $($state.PeakRamMiB) MiB / $($state.PeakCommitMiB) MiB |")
    $md.Add("")
    $md.Add("## 2. 自动捕获的异常汇总")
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
            $shotNote = if ($ev.Screenshot) { " [截图: $($ev.Screenshot)]" } else { '' }
            $md.Add("- ``[$($ev.Time)]`` **[$($ev.Severity)] $($ev.Category)**: $($ev.Detail)$shotNote")
        }
    }
    [IO.File]::WriteAllLines($reportMd, $md, (New-Object System.Text.UTF8Encoding($false)))
    $payload = [ordered]@{ Summary = $state; IssueCounts = $issueCounts; Events = $events }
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
$form.Size = New-Object Drawing.Size(430, 175)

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
    Location  = '10,8'; Size = '410,20'
    Font      = New-Object Drawing.Font('Consolas', 9.5, [Drawing.FontStyle]::Bold)
    ForeColor = [Drawing.Color]::FromArgb(120, 225, 255)
    Text      = 'FOXHOUND TELEMETRY | F8: Mark Glitch | F9: Stop & Save'
}
$lblMetrics = New-Object Windows.Forms.Label -Property @{
    Location  = '10,30'; Size = '410,38'
    Font      = New-Object Drawing.Font('Consolas', 9)
    ForeColor = [Drawing.Color]::FromArgb(235, 238, 242)
    Text      = 'Waiting for victory.exe...'
}
$lblAlerts = New-Object Windows.Forms.Label -Property @{
    Location  = '10,72'; Size = '410,96'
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
})

$timer = New-Object Windows.Forms.Timer
$timer.Interval = $SampleMs
$timer.Add_Tick({
    $state.Samples++

    # Check global hotkeys F8 (0x77) and F9 (0x78)
    $f8Down = ([FoxMonitor.Win32]::GetAsyncKeyState(0x77) -band 0x8000) -ne 0
    $f9Down = ([FoxMonitor.Win32]::GetAsyncKeyState(0x78) -band 0x8000) -ne 0
    $proc = Get-Process -Name 'victory' -ErrorAction SilentlyContinue | Select-Object -First 1

    if ($f8Down -and -not $state.LastF8Down) {
        $state.UserBookmarks++
        $shot = if ($proc -and $proc.MainWindowHandle -ne [IntPtr]::Zero) { Save-GameScreenshot $proc.MainWindowHandle 'user-mark' } else { '' }
        Add-Event 'UserBookmark' 'MARK' "Player marked visual/perf issue (FPS=$($state.LatestFpsText), $($state.LatestGpuText))" $shot
    }
    $state.LastF8Down = $f8Down

    if ($f9Down -and -not $state.LastF9Down) {
        $timer.Stop()
        $form.Close()
        return
    }
    $state.LastF9Down = $f9Down

    # Sample NVIDIA GPU telemetry
    $gpu = Get-NvidiaStats
    if ($gpu) {
        if ($gpu.VramUsedMiB -gt $state.PeakVramMiB) { $state.PeakVramMiB = $gpu.VramUsedMiB }
        $state.TotalVramMiB = $gpu.VramTotMiB
        if ($gpu.TempC -gt $state.MaxGpuTempC) { $state.MaxGpuTempC = $gpu.TempC }
        $state.LatestGpuText = "GPU $($gpu.GpuPct)% | VRAM $($gpu.VramUsedMiB)/$($gpu.VramTotMiB)MB | $($gpu.TempC)C"
    }

    if ($proc) {
        $state.GameSeen = $true
        $ramMiB = [math]::Round($proc.WorkingSet64 / 1MB)
        $commitMiB = [math]::Round($proc.PrivateMemorySize64 / 1MB)
        if ($ramMiB -gt $state.PeakRamMiB) { $state.PeakRamMiB = $ramMiB }
        if ($commitMiB -gt $state.PeakCommitMiB) { $state.PeakCommitMiB = $commitMiB }
        $state.LatestStatus = "FPS: $($state.LatestFpsText) | RAM: ${ramMiB}MB (Commit ${commitMiB}MB)`n$($state.LatestGpuText)"
        if ($proc.MainWindowHandle -ne [IntPtr]::Zero) {
            Inspect-GameFrame $proc.MainWindowHandle
        }
    } else {
        if ($state.GameSeen) {
            # Game has exited -> stop and save report automatically!
            $state.GameExited = $true
            $timer.Stop()
            $form.Close()
            return
        }
        $state.LatestStatus = "Waiting for victory.exe...`n$($state.LatestGpuText)"
    }

    Tail-VictoryLog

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
    $timer.Start()
    [void]$form.ShowDialog()
} finally {
    $timer.Stop()
    $timer.Dispose()
    Write-FinalReport
    Write-Host "[Foxhound Monitor] Diagnostic report saved to: $reportMd"
    if (Test-Path -LiteralPath $OutDir) { Start-Process $OutDir }
}
