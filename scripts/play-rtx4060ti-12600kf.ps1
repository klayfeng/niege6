# Tuned launcher wrapper for NVIDIA RTX 4060 Ti (8 GB or 16 GB) + Intel i5-12600KF (6P+4E / 16T) + 32 GB RAM.
# Auto-detects 8 GB vs 16 GB VRAM on the RTX 4060 Ti and configures:
#   - Phase 1: 16 MiB Placed-Resource Slab allocator (VICTORY_AHEAD_SLAB=1) + DLSS/FG VRAM guard band
#   - Phase 2: Zero-Shadow SEC_COMMIT physical sections + OpenExistingHeapFromFileMapping + ReBAR WC_BAR
#   - Phase 3: Sparse Texture Residency + Adaptive Mip-0 withholding under VRAM pressure
#   - NVIDIA Visual Fixes:
#       * Removes Wave32 blocky water patches (5dc3b25986622949, 6f225b641c5b0708; use -KeepWaterLight to re-enable)
#       * Prevents solid black indoor/shadow patches (VICTORY_AMBIENT=0.9, VICTORY_AMBIENT_SPECULAR=1)
#       * Prevents milky/white air-scattering washout (VICTORY_AMBIENT_AIR=1.5, VICTORY_EARLY_DEPTH=1)
#       * Boosts distant scene clarity via settings.xml (16x AF, lodScale=1.15, grassLod=1.0, motionBlur=false)
#
# Usage:
#   .\scripts\play-rtx4060ti-12600kf.ps1 -Exe 'D:\Games\MyCopy'
#   .\scripts\play-rtx4060ti-12600kf.ps1 -Exe 'D:\Games\MyCopy' -Dlss quality -KeepWaterLight
#   .\scripts\play-rtx4060ti-12600kf.ps1 -Exe 'D:\Games\MyCopy' -NoZeroShadow -StockGraphics
param(
    [Parameter(Mandatory)][string]$Exe,
    [ValidateSet('diag', 'release')][string]$Build = 'release',
    [ValidateSet('1440', '1080to1440', '4k')][string]$Res = '1440',
    [ValidateSet('off', 'dlaa', 'quality', 'balanced', 'performance')][string]$Dlss = 'balanced',
    [switch]$NoFrameGen,
    [switch]$NoZeroShadow,
    [switch]$KeepWaterLight,
    [switch]$StockGraphics,
    [switch]$Monitor,
    [switch]$SkipPreflight,
    [switch]$SeriesS,
    [ValidateRange(0, 1000)][int]$Fps = 0,
    [switch]$PrepareOnly,
    [switch]$NoPrepare,
    [hashtable]$More = @{}
)
$ErrorActionPreference = 'Stop'

# Detect RTX 4060 Ti VRAM (8 GB vs 16 GB) from driver registry (WMI AdapterRAM caps at 4 GB).
$vramGB = 8
Get-ChildItem 'HKLM:\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}' -ErrorAction SilentlyContinue | ForEach-Object {
    $p = Get-ItemProperty $_.PSPath -ErrorAction SilentlyContinue
    if ($p.DriverDesc -match 'NVIDIA|GeForce|RTX' -and $p.'HardwareInformation.qwMemorySize') {
        $gb = [math]::Round([uint64]$p.'HardwareInformation.qwMemorySize' / 1GB)
        if ($gb -gt $vramGB) { $vramGB = $gb }
    }
}

# Apply distant-LOD / 16x AF / motion-blur-off tuning to settings.xml (backs up settings.xml.orig once).
$dataDir = if ($env:VICTORY_DATA_DIR) { $env:VICTORY_DATA_DIR } else { Join-Path $env:LOCALAPPDATA 'victory\data' }
if (Test-Path -LiteralPath $dataDir) {
    $settingsFile = Get-ChildItem -LiteralPath $dataDir -Filter settings.xml -Recurse -ErrorAction SilentlyContinue |
        Where-Object { $_.Directory.Name -eq 'settings' } | Select-Object -First 1
    if ($settingsFile) {
        $origFile = "$($settingsFile.FullName).orig"
        if (-not (Test-Path -LiteralPath $origFile)) { Copy-Item -LiteralPath $settingsFile.FullName -Destination $origFile }
        $xmlText = [IO.File]::ReadAllText($origFile)
        if (-not $StockGraphics) {
            $gfx = @{
                lodScale               = if ($vramGB -ge 14) { '1.200000' } else { '1.100000' }
                grassLod               = '1.000000'
                anisotropicFiltering   = '16'
                motionBlur             = 'false'
                maxTexUpgradesPerFrame = '12'
            }
            foreach ($k in $gfx.Keys) {
                $xmlText = [regex]::Replace($xmlText, "(<$k value=`")[^`"]*(`" />)", "`${1}$($gfx[$k])`${2}")
            }
        }
        [IO.File]::WriteAllText($settingsFile.FullName, $xmlText, (New-Object System.Text.UTF8Encoding($false)))
    }
}

# Windows 10 compatibility check: ensure D3D12 Agility SDK (D3D12Core.dll) is present beside victory.exe.
$repoRoot = Split-Path $PSScriptRoot -Parent
$binDir = Join-Path $repoRoot (if ($Build -eq 'diag') { 'target\diag' } else { 'target\release' })
$victoryBin = Join-Path $binDir 'victory.exe'
if ([Environment]::OSVersion.Version.Build -lt 22000 -and (Test-Path -LiteralPath $binDir)) {
    $d3d12Core = Join-Path $binDir 'D3D12\D3D12Core.dll'
    if (-not (Test-Path -LiteralPath $d3d12Core)) {
        Write-Warning "[foxhound-rtx4060ti] Windows 10 detected without D3D12 Agility SDK ($d3d12Core). Fetching automatically..."
        try {
            & (Join-Path $PSScriptRoot 'get-d3d12.ps1') -Dir $binDir
        } catch {
            Write-Warning "[foxhound-rtx4060ti] Agility SDK download failed ($($_.Exception.Message)). Run .\scripts\get-d3d12.ps1 -Dir '$binDir' manually."
        }
    }
}

$useFg = (-not $NoFrameGen) -and ($Dlss -ne 'off')

# Sandboxed DLSS/Streamline preflight probe (prevents startup crash when Streamline DLLs are missing or refused).
if (-not $SkipPreflight -and -not $PrepareOnly -and $Dlss -ne 'off' -and (Test-Path -LiteralPath $victoryBin)) {
    try {
        $probe = Start-Process -FilePath $victoryBin -ArgumentList @('upscaler-check', '--device') -NoNewWindow -Wait -PassThru -ErrorAction Stop
        if ($probe.ExitCode -ne 0) {
            Write-Warning "[foxhound-rtx4060ti] DLSS preflight check failed (exit $($probe.ExitCode)); automatically falling back to Dlss=off & FrameGen=off so the game still starts cleanly."
            $Dlss = 'off'
            $useFg = $false
        }
    } catch {
        Write-Warning "[foxhound-rtx4060ti] DLSS preflight probe could not run ($($_.Exception.Message)); continuing with requested settings."
    }
}
$guardMb = if ($useFg) { '640' } elseif ($Dlss -ne 'off') { '384' } else { '0' }
$leaveOut = if ($KeepWaterLight) {
    '02384a60fda6f2d0,731a39171b568298'
} else {
    # Also exclude the two Wave32 tiled water-light shaders that produce black blocky patches on NVIDIA (+~15 ms GPU saved)
    '02384a60fda6f2d0,731a39171b568298,5dc3b25986622949,6f225b641c5b0708'
}

$tuned = @{
    # 1. NVIDIA Placed-Resource Slab allocator (16 MiB heaps instead of per-buffer CreateCommittedResource)
    VICTORY_AHEAD_SLAB           = '1'
    VICTORY_BUFFERS_AHEAD        = if ($vramGB -ge 14) { '4096' } else { '2048' }
    # 2. Local VRAM guard band for DLSS-SR + DLSS-FG + Reflex
    VICTORY_DLSS_VRAM_GUARD_MB   = $guardMb
    # 3. 32 GB RAM: disable small-RAM throttling and never page physical memory to NVMe
    VICTORY_RESIDENCY_LIMITED    = '0'
    VICTORY_FILE_PHYSICAL        = '0'
    # 4. Intel i5-12600KF (6P + 4E = 16T): keep hot list-translation on 6 P-cores, helpers below-normal on E-cores
    VICTORY_THIN_THREADS         = '6'
    VICTORY_LAND_THREADS         = '2'
    VICTORY_PIPELINE_WORKERS     = '4'
    VICTORY_HELPER_PRIORITY      = '1'
    # 5. Phase 3 Sparse Texture Residency & Adaptive Mip-0 Eviction
    VICTORY_LEVELS_ON_DEMAND     = '1'
    VICTORY_ADAPTIVE_MIPS        = '1'
    VICTORY_LEVELS_MIN_KB        = if ($vramGB -ge 14) { '1024' } else { '512' }
    VICTORY_TEXTURE_MAX          = if ($vramGB -ge 14) { '2048' } else { '1024' }
    # 6. Phase 2 Zero-Shadow Unified Backing (32 GB RAM)
    VICTORY_PORT_CONSTANTS       = if ($NoZeroShadow) { '0' } else { '1' }
    VICTORY_XMEM_COMMIT_SECTIONS = if ($NoZeroShadow) { '0' } else { '1' }
    VICTORY_ZERO_SHADOW          = if ($NoZeroShadow) { '0' } else { '1' }
    VICTORY_WC_BAR               = if ($NoZeroShadow) { '0' } else { '1' }
    # 7. NVIDIA Visual Artifact Fixes (blocky water, solid black shadows, milky white indoor haze)
    VICTORY_LEAVE_OUT            = $leaveOut
    VICTORY_AMBIENT              = '0.9'
    VICTORY_AMBIENT_AIR          = '1.5'
    VICTORY_AMBIENT_SPECULAR     = '1'
    VICTORY_EARLY_DEPTH          = '1'
    # 8. M3-M5 upgrades: 500 Hz low-latency input, 458k NVIDIA dynamic slots, generalized safe Wave32 widening
    VICTORY_INPUT_POLL_MS        = '2'
    VICTORY_DYNAMIC_SLOTS        = '458752'
    VICTORY_WAVE_WIDE            = 'safe'
    # Cap mid-gameplay graphics PSO stalls at 24 ms (vs 500 ms default) while keeping screen/compute intact
    VICTORY_PIPELINE_WAIT_MS     = '24'
    # 9. Keep compute wait intact so character faces never break
    VICTORY_COMPUTE_WAIT_MS      = '5000'
}

foreach ($k in $More.Keys) { $tuned[$k] = $More[$k] }

$zs = if ($NoZeroShadow) { 'Off' } else { 'On (SEC_COMMIT + FileMapping + WC_BAR)' }
$waterMode = if ($KeepWaterLight) { 'StockLight' } else { 'CleanWater (no blocky tiles)' }
$gfxMode = if ($StockGraphics) { 'Stock' } else { 'CrispDistantLOD+16xAF' }
Write-Host "[foxhound-rtx4060ti] VRAM=${vramGB}GB | DLSS=$Dlss | FG=$useFg | Guard=${guardMb}MB | ZeroShadow=$zs | Water=$waterMode | Gfx=$gfxMode"

$argsHash = @{
    Exe   = $Exe
    Build = $Build
    Res   = $Res
    Dlss  = $Dlss
    More  = $tuned
}
if ($useFg)       { $argsHash.FrameGen    = $true }
if ($SeriesS)     { $argsHash.SeriesS     = $true }
if ($Fps -gt 0)   { $argsHash.Fps         = $Fps }
if ($PrepareOnly) { $argsHash.PrepareOnly = $true }
if ($NoPrepare)   { $argsHash.NoPrepare   = $true }

if ($Monitor -and -not $PrepareOnly) {
    $monScript = Join-Path $PSScriptRoot 'monitor-overlay.ps1'
    Start-Process -FilePath 'powershell.exe' -ArgumentList @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-WindowStyle', 'Hidden', '-File', "`"$monScript`"")
    Write-Host "[foxhound-rtx4060ti] Transparent click-through telemetry overlay started (F8: bookmark glitch, F9: stop & save report)"
}

& (Join-Path $PSScriptRoot 'play-foxhound.ps1') @argsHash
