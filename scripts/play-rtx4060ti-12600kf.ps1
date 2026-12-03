# Tuned launcher wrapper for NVIDIA RTX 4060 Ti (8 GB or 16 GB) + Intel i5-12600KF (6P+4E / 16T) + 32 GB RAM.
# (Syntax fixed for PowerShell 5.1/7 compatibility: the original used if-expressions inside
# hashtable literals, which no PowerShell version parses.)
# Auto-detects 8 GB vs 16 GB VRAM on the RTX 4060 Ti and configures:
#   - Phase 1: 16 MiB Placed-Resource Slab allocator (VICTORY_AHEAD_SLAB=1) + DLSS/FG VRAM guard band
#   - Phase 2: Zero-Shadow SEC_COMMIT physical sections + OpenExistingHeapFromFileMapping + ReBAR WC_BAR
#   - Phase 3: Sparse Texture Residency + Adaptive Mip-0 withholding under VRAM pressure
#   - NVIDIA Visual Fixes: blocky water patches left out, ambient/air/specular tuning,
#     distant scene clarity via settings.xml (16x AF, lodScale, motion blur off)
#
# Usage:
#   .\scripts\play-rtx4060ti-12600kf.ps1 -Exe 'D:\Games\MyCopy'
#   .\scripts\play-rtx4060ti-12600kf.ps1 -Exe 'D:\Games\MyCopy' -Dlss quality -KeepWaterLight
param(
    [Parameter(Mandatory)][string]$Exe,
    [ValidateSet('diag', 'release')][string]$Build = 'release',
    [ValidateSet('1440', '1080to1440', '4k')][string]$Res = '1440',
    [ValidateSet('off', 'dlaa', 'quality', 'balanced', 'performance')][string]$Dlss = 'balanced',
    [switch]$NoFrameGen,
    [switch]$NoZeroShadow,
    [switch]$NoUploadQueue,
    [switch]$NoNarrowBarriers,
    [switch]$NoSubmitSplit,
    [switch]$SubmitOverlap,
    [switch]$GpuDetile,
    [ValidateSet('off', 'plan', 'on')][string]$AsyncQueue = 'off',
    [switch]$CompactPageDir,
    [switch]$BvhFastMath,
    [switch]$DxrShadows,
    [switch]$SlotRemap,
    [switch]$IsolatedPso,
    [switch]$NoAmbientGtao,
    [switch]$PortConstants,
    [switch]$KeepWaterLight,
    [switch]$StockGraphics,
    [switch]$NoMonitor,
    [switch]$SkipPreflight,
    [switch]$SeriesS,
    [ValidateRange(0, 1000)][int]$Fps = 60,
    [switch]$PrepareOnly,
    [switch]$NoPrepare,
    [ValidateSet('gta5', 'legacy')][string]$ControlPreset = 'gta5',
    [string]$ControlsFile = '',
    [string]$LodScale = '',
    [string]$GrassLod = '',
    [string]$Aniso = '',
    [string]$MotionBlur = '',
    [string]$RtDynamicShadows = '',
    [string]$StreamlineDir = '',
    [hashtable]$More = @{}
)
$ErrorActionPreference = 'Stop'

if (-not [string]::IsNullOrWhiteSpace($StreamlineDir)) {
    $env:VICTORY_STREAMLINE_DIR = $StreamlineDir
}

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
if ($env:VICTORY_DATA_DIR) { $dataDir = $env:VICTORY_DATA_DIR } else { $dataDir = Join-Path $env:LOCALAPPDATA 'victory\data' }
if (Test-Path -LiteralPath $dataDir) {
    $settingsFile = Get-ChildItem -LiteralPath $dataDir -Filter settings.xml -Recurse -ErrorAction SilentlyContinue |
        Where-Object { $_.Directory.Name -eq 'settings' } | Select-Object -First 1
    if ($settingsFile) {
        $origFile = "$($settingsFile.FullName).orig"
        if (-not (Test-Path -LiteralPath $origFile)) { Copy-Item -LiteralPath $settingsFile.FullName -Destination $origFile }
        $xmlText = [IO.File]::ReadAllText($origFile)
        if (-not $StockGraphics) {
            if ($vramGB -ge 14) { $lod = '1.000000'; $grass = '0.850000' } else { $lod = '0.900000'; $grass = '0.750000' }
            if (-not [string]::IsNullOrWhiteSpace($LodScale)) { $lod = $LodScale }
            if (-not [string]::IsNullOrWhiteSpace($GrassLod)) { $grass = $GrassLod }
            $anisoVal = if (-not [string]::IsNullOrWhiteSpace($Aniso)) { $Aniso } else { '16' }
            $blurVal = if (-not [string]::IsNullOrWhiteSpace($MotionBlur)) { $MotionBlur } else { 'false' }
            $rtShadowVal = if (-not [string]::IsNullOrWhiteSpace($RtDynamicShadows)) { $RtDynamicShadows } else { 'false' }
            $mipBias = switch ($Dlss) {
                'quality'     { '-0.450000' }
                'balanced'    { '-0.650000' }
                'performance' { '-0.850000' }
                default       { '0.000000' }
            }
            $gfx = @{
                lodScale               = $lod
                grassLod               = $grass
                anisotropicFiltering   = $anisoVal
                motionBlur             = $blurVal
                maxTexUpgradesPerFrame = '12'
                manualMipBias          = $mipBias
                ssroSampleCount        = '1'
                waterReflectionResX    = '384'
                waterReflectionResY    = '192'
                smallCullThreshold     = '1.150000'
                rtDynamicShadows       = $rtShadowVal
            }
            if ($Dlss -ne 'off') {
                # Disable RAGE built-in FSR sharpening when DLSS 4 Transformer (Preset K) is active
                $gfx.sharpenEnabled = 'false'
                $gfx.fsrSharpen     = '0.000000'
            }
            if ($Fps -gt 0) {
                # Match RAGE XML frame targets to the unlocked native cap (paired with VICTORY_FRAME_INTERVAL_MS)
                $gfx.desiredFPS     = [string]$Fps
                $gfx.frameRateLimit = [string]$Fps
            }
            foreach ($k in $gfx.Keys) {
                $xmlText = [regex]::Replace($xmlText, "(<$k value=`")[^`"]*(`" />)", "`${1}$($gfx[$k])`${2}")
            }
            if ($Res -ne '4k') {
                # Match UI overlay target to 1440p instead of downscaling from 4K
                $xmlText = [regex]::Replace(
                    $xmlText,
                    '(<uiResolution>\s*<width value=")[^"]*("\s*/>\s*<height value=")[^"]*("\s*/>\s*</uiResolution>)',
                    '${1}2560${2}1440${3}'
                )
            }
        }
        [IO.File]::WriteAllText($settingsFile.FullName, $xmlText, (New-Object System.Text.UTF8Encoding($false)))
    }
}

# Windows 10 compatibility check: ensure D3D12 Agility SDK (D3D12Core.dll) is present beside victory.exe.
$repoRoot = Split-Path $PSScriptRoot -Parent
if ($Build -eq 'diag') { $binSub = 'target\diag' } else { $binSub = 'target\release' }
$binDir = Join-Path $repoRoot $binSub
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
if ($useFg) { $guardMb = '640' } elseif ($Dlss -ne 'off') { $guardMb = '384' } else { $guardMb = '0' }
if ($KeepWaterLight) {
    $leaveOut = '02384a60fda6f2d0,731a39171b568298'
} else {
    # Also exclude the two Wave32 tiled water-light shaders that produce black blocky patches on NVIDIA (+~15 ms GPU saved)
    $leaveOut = '02384a60fda6f2d0,731a39171b568298,5dc3b25986622949,6f225b641c5b0708'
}

if ($vramGB -ge 14) { $bufsAhead = '2048'; $levelsMin = '1024'; $texRoomPct = '92'; $adaptiveMips = '0' } else { $bufsAhead = '1536'; $levelsMin = '512'; $texRoomPct = '88'; $adaptiveMips = '1' }
if ($NoZeroShadow) { $zsOn = '0' } else { $zsOn = '1' }
# On RTX 4060 Ti (PCIe 4.0 x8), keep the 174 MB constants+skinning heap in 288 GB/s GDDR6 VRAM
# using lazy compares + narrowed flight tracking instead of streaming GPU reads over PCIe x8.
# Pass -PortConstants to A/B test VICTORY_PORT_CONSTANTS=1.
if ($PortConstants -and -not $NoZeroShadow) { $portConstOn = '1'; $wcBarOn = '1' } else { $portConstOn = '0'; $wcBarOn = '0' }
if ($NoUploadQueue -or $portConstOn -eq '1') { $upqVal = '0' } else { $upqVal = '2' }
if ($NoNarrowBarriers) { $narrowVal = '0' } else { $narrowVal = '1' }
if ($NoSubmitSplit) { $splitVal = '0' } else { $splitVal = '1' }
if ($SubmitOverlap) { $overlapVal = '1' } else { $overlapVal = '0' }
if ($GpuDetile) { $gpuDetileVal = '1' } else { $gpuDetileVal = '0' }
$asyncQVal = switch ($AsyncQueue) {
    'plan' { 'plan' }
    'on'   { '1' }
    default { '0' }
}
if ($CompactPageDir) { $compactPageVal = '1' } else { $compactPageVal = '0' }
if ($BvhFastMath) { $bvhFastVal = '1' } else { $bvhFastVal = '0' }
if ($DxrShadows) { $dxrVal = '1' } else { $dxrVal = '0' }
if ($SlotRemap) { $slotRemapVal = '1' } else { $slotRemapVal = '0' }
if ($IsolatedPso) { $isoPsoVal = '1' } else { $isoPsoVal = '0' }
if ($NoAmbientGtao) { $gtaoVal = '0' } else { $gtaoVal = '1' }
$resolvedControlsFile = $ControlsFile
if ([string]::IsNullOrWhiteSpace($resolvedControlsFile)) {
    $defaultControls = Join-Path $env:LOCALAPPDATA 'victory\controls.txt'
    if (Test-Path -LiteralPath $defaultControls) {
        $resolvedControlsFile = $defaultControls
    }
}

$tuned = @{
    # 1. NVIDIA Placed-Resource Slab allocator (16 MiB heaps instead of per-buffer CreateCommittedResource)
    VICTORY_AHEAD_SLAB           = '1'
    VICTORY_BUFFERS_AHEAD        = $bufsAhead
    # 2. Local VRAM guard band for DLSS-SR + DLSS-FG + Reflex
    VICTORY_DLSS_VRAM_GUARD_MB   = $guardMb
    # 3. 32 GB RAM: keep small-RAM commit budgets active (prevents >32 GB commit paging) and never page physical memory to NVMe
    VICTORY_RESIDENCY_LIMITED    = '1'
    VICTORY_FILE_PHYSICAL        = '0'
    # 4. Intel i5-12600KF (6P+4E = 16T): P-core first affinity + E-core pool spread + parallel recording/refresh
    VICTORY_TITLE_AFFINITY       = 'fast'
    VICTORY_TITLE_SLOW_SPREAD    = '1'
    VICTORY_THIN_THREADS         = '10'
    VICTORY_LAND_THREADS         = '4'
    VICTORY_WIDE_THREADS         = '8'
    VICTORY_WIDE_SPIN            = '250'
    VICTORY_WIDE_MERGE           = '1'
    VICTORY_JOIN_PARTS           = '24'
    VICTORY_JOIN_LISTS           = '128'
    VICTORY_SUBMIT_FRAMES        = '2'
    VICTORY_LATE_WAIT_LISTS      = '512'
    VICTORY_PLACED_ORDER         = '1'
    VICTORY_PLACED_READS         = '1'
    VICTORY_CARD_STEPS_INPLACE   = '1'
    # Disable CARD_AWAKE dummy 500Hz GPU keep-alive dispatches (measured -1.6 fps on RTX 40-series)
    VICTORY_CARD_AWAKE           = '0'
    # Batch 2/2.5 GPU barrier folding, tightened lazy compares & CPU descriptor/table overhead cuts
    VICTORY_UAV_FOLD             = '1'
    VICTORY_WAIT_SHARE           = '1'
    VICTORY_QUIET_WAITS          = '1'
    # Batch 3: async COPY-queue buffer uploads (>=2 MiB gate) + fine-grained narrow Enhanced Barriers
    VICTORY_UPLOAD_QUEUE         = $upqVal
    VICTORY_NARROW_BARRIERS      = $narrowVal
    VICTORY_LAZY_COMPARE_MB      = '64'
    VICTORY_LAZY_HOT             = '16'
    VICTORY_LAZY_SWEEP           = '32'
    VICTORY_LAZY_NARROW          = '1'
    VICTORY_CARD_ALL             = '1'
    VICTORY_DUE_INDEX            = '1'
    VICTORY_TABLE_SAME           = '1'
    VICTORY_ASYNC_PRESENT        = '1'
    VICTORY_PIPELINE_WORKERS     = '6'
    VICTORY_HELPER_PRIORITY      = '1'
    # 5. Texture Residency: keep VICTORY_LEVELS_ON_DEMAND='0' so VICTORY_HELD_LEVELS stays active
    # (saves ~4-5 GB VRAM & avoids 0-tile black terrain patches when VRAM is full; allows PC-RAM fallback)
    VICTORY_LEVELS_ON_DEMAND     = '0'
    VICTORY_ADAPTIVE_MIPS        = $adaptiveMips
    VICTORY_LEVELS_MIN_KB        = $levelsMin
    VICTORY_TEXTURE_ROOM_PERCENT = $texRoomPct
    # 6. Local GDDR6 Constants + Zero-Shadow Tiered Routing (32 GB RAM)
    VICTORY_PORT_CONSTANTS       = $portConstOn
    # Keep 64-bit GPU buffers in 288 GB/s local GDDR6 VRAM (PORT_64BIT=1 forces 408-703 MB over PCIe 4.0 x8)
    VICTORY_PORT_64BIT           = '0'
    VICTORY_FAST_MEMORY          = '1'
    VICTORY_XMEM_COMMIT_SECTIONS = $zsOn
    VICTORY_ZERO_SHADOW          = $zsOn
    VICTORY_ZERO_SHADOW_TIERED   = $zsOn
    VICTORY_WC_BAR               = $wcBarOn
    VICTORY_WC_BAR_MIN_KB        = '256'
    # 6a. P0-P3 Submission Pipeline Split, Overlap, GPU Detile, Async Compute & DXR/Descriptor Gates
    VICTORY_SUBMIT_SPLIT         = $splitVal
    VICTORY_RELAY_COPY           = $splitVal
    VICTORY_OFF_LINE             = $splitVal
    VICTORY_ASK_FIRST            = $splitVal
    VICTORY_HEAP_SYNC_FIRST      = $splitVal
    VICTORY_PRESENT_ON_SEND      = $splitVal
    VICTORY_SUBMIT_OVERLAP       = $overlapVal
    VICTORY_GPU_DETILE           = $gpuDetileVal
    VICTORY_ASYNC_QUEUE          = $asyncQVal
    VICTORY_COMPACT_PAGE_DIR     = $compactPageVal
    VICTORY_BVH_FAST_MATH        = $bvhFastVal
    VICTORY_DXR_HW               = $dxrVal
    VICTORY_SLOT_REMAP           = $slotRemapVal
    VICTORY_ISOLATED_PSO         = $isoPsoVal
    # 6b. Upload & indirect batching:
    #     - VICTORY_SEND_BAR=0 when constants are in local GDDR6 (avoids 31 MB + 194k scattered
    #       CPU writes stalling the submitting thread over PCIe 4.0 x8 BAR1; enabled only with -PortConstants)
    #     - VICTORY_INDIRECT_MERGE=1: batch consecutive identical ExecuteIndirect draws on dense scenes
    VICTORY_SEND_BAR             = $portConstOn
    VICTORY_SCRATCH_CARD         = $zsOn
    VICTORY_ALIAS_DIRECT         = '1'
    VICTORY_VRAM_RESERVE         = '1'
    VICTORY_LIBRARY_PRIMED       = '1'
    VICTORY_SWEEP_EVERY_MS       = '15000'
    VICTORY_INDIRECT_MERGE       = '1'
    # Lower WC readback threshold from 1024 KB -> 256 KB to slash ~362 GPU compare passes/frame
    # while preserving tiny (< 256 KB) exposure/occlusion CPU readbacks.
    VICTORY_WC_NO_BACK_MIN_KB    = '256'
    # 7. NVIDIA Visual Artifact Fixes (blocky water, solid black shadows, milky white indoor haze)
    VICTORY_LEAVE_OUT            = $leaveOut
    VICTORY_AMBIENT              = '0.8'
    VICTORY_AMBIENT_AIR          = '0.5'
    VICTORY_AMBIENT_SPECULAR     = '1'
    VICTORY_AMBIENT_GTAO         = $gtaoVal
    VICTORY_AMBIENT_TEMPORAL     = $gtaoVal
    VICTORY_EARLY_DEPTH          = '1'
    VICTORY_WATER_WAVE32_FIX     = '1'
    # Batch 3 shader fast paths: skip unbuilt BVH node reads (with occluded shadow stand-in) & scrub NaN/Inf
    VICTORY_BVH_MISS             = '1'
    VICTORY_NAN_SCRUB            = '1'
    # 8. M3-M5 upgrades: 500 Hz low-latency input, GTA5 keyboard/mouse preset, 458k NVIDIA dynamic slots, safe Wave32
    VICTORY_INPUT_POLL_MS        = '2'
    VICTORY_CONTROLS_PRESET      = $ControlPreset
    VICTORY_DYNAMIC_SLOTS        = '458752'
    VICTORY_WAVE_WIDE            = 'safe'
    # Cap mid-gameplay non-bake graphics PSO stalls at 120 ms (vs 500 ms default; 24 ms dropped first-seen NPC clothing/skin shaders)
    VICTORY_PIPELINE_WAIT_MS     = '120'
    # 9. Keep compute wait intact so character faces never break
    VICTORY_COMPUTE_WAIT_MS      = '5000'
}

if (-not [string]::IsNullOrWhiteSpace($resolvedControlsFile)) {
    $tuned.VICTORY_CONTROLS_FILE = $resolvedControlsFile
}

if ($Dlss -ne 'off') {
    # DLSS 4 Transformer model (Preset K, verified on RTX 4060 Ti NGX 310.9.16)
    $tuned.VICTORY_DLSS_PRESET = 'k'
}
if ($Fps -gt 0) {
    # Patch both the GPU pacing clock and the title's own 30 fps internal limiter (victory_loader::frame_rate)
    $tuned.VICTORY_FRAME_INTERVAL_MS = ([math]::Round(1000.0 / $Fps, 3)).ToString([System.Globalization.CultureInfo]::InvariantCulture)
}

foreach ($k in $More.Keys) { $tuned[$k] = $More[$k] }

if ($NoZeroShadow) { $zs = 'Off' } elseif ($PortConstants) { $zs = 'On (PortConstants+WC_BAR)' } else { $zs = 'LocalGDDR6+LazyCompare64MB' }
if ($KeepWaterLight) { $waterMode = 'StockLight' } else { $waterMode = 'CleanWater (no blocky tiles)' }
if ($StockGraphics) { $gfxMode = 'Stock' } else { $gfxMode = 'PresetK+MipBias+CrispLOD+16xAF' }
if ($Fps -gt 0) { $fpsLabel = "${Fps}fps" } else { $fpsLabel = 'Stock30' }
Write-Host "[foxhound-rtx4060ti] VRAM=${vramGB}GB | DLSS=$Dlss(K) | FG=$useFg | Cap=$fpsLabel | UpQ=${upqVal}MiB | Narrow=$narrowVal | Mem=$zs | Water=$waterMode | Gfx=$gfxMode"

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

if (-not $NoMonitor -and -not $PrepareOnly) {
    $monScript = Join-Path $PSScriptRoot 'monitor-overlay.ps1'
    # The overlay uses PowerShell 7 syntax; prefer pwsh, fall back to Windows PowerShell.
    $monPsh = 'powershell.exe'
    $pwsh = Get-Command 'pwsh' -ErrorAction SilentlyContinue
    if ($pwsh) { $monPsh = $pwsh.Source }
    Start-Process -FilePath $monPsh -ArgumentList @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-WindowStyle', 'Hidden', '-File', "`"$monScript`"")
    Write-Host "[foxhound-rtx4060ti] Transparent click-through telemetry overlay started (F8: bookmark glitch, F9: stop & save report)"
}

& (Join-Path $PSScriptRoot 'play-foxhound.ps1') @argsHash
