# Tuned launcher wrapper for NVIDIA RTX 4060 Ti (8 GB or 16 GB) + Intel i5-12600KF (6P+4E / 16T) + 32 GB RAM.
# Auto-detects 8 GB vs 16 GB VRAM on the RTX 4060 Ti and configures:
#   - 16 MiB Placed-Resource Slab allocator (VICTORY_AHEAD_SLAB=1) to eliminate NVIDIA CreateCommittedResource stalls
#   - NVIDIA Streamline DLSS Super Resolution + DLSS Frame Generation (with local VRAM guard band)
#   - Hybrid 12600KF thread sizing (6 P-core thin threads + below-normal helpers parked onto the 4 E-cores)
#   - 32 GB RAM full in-memory mode (VICTORY_RESIDENCY_LIMITED=0, never pages physical memory to NVMe)
#
# Usage:
#   .\scripts\play-rtx4060ti-12600kf.ps1 -Exe 'D:\Games\MyCopy'
#   .\scripts\play-rtx4060ti-12600kf.ps1 -Exe 'D:\Games\MyCopy' -Dlss quality -NoFrameGen
#   .\scripts\play-rtx4060ti-12600kf.ps1 -Exe 'D:\Games\MyCopy' -Res 1440 -PrepareOnly
param(
    [Parameter(Mandatory)][string]$Exe,
    [ValidateSet('diag', 'release')][string]$Build = 'release',
    [ValidateSet('1440', '1080to1440', '4k')][string]$Res = '1440',
    [ValidateSet('off', 'dlaa', 'quality', 'balanced', 'performance')][string]$Dlss = 'balanced',
    [switch]$NoFrameGen,
    [switch]$NoZeroShadow,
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

$useFg = (-not $NoFrameGen) -and ($Dlss -ne 'off')
$guardMb = if ($useFg) { '640' } elseif ($Dlss -ne 'off') { '384' } else { '0' }

$tuned = @{
    # 1. NVIDIA Placed-Resource Slab allocator (16 MiB heaps instead of per-buffer CreateCommittedResource)
    VICTORY_AHEAD_SLAB          = '1'
    VICTORY_BUFFERS_AHEAD       = if ($vramGB -ge 14) { '4096' } else { '2048' }
    # 2. Local VRAM guard band for DLSS-SR + DLSS-FG + Reflex
    VICTORY_DLSS_VRAM_GUARD_MB  = $guardMb
    # 3. 32 GB RAM: disable small-RAM throttling and never page physical memory to NVMe
    VICTORY_RESIDENCY_LIMITED   = '0'
    VICTORY_FILE_PHYSICAL       = '0'
    # 4. Intel i5-12600KF (6P + 4E = 16T): keep hot list-translation on 6 P-cores, helpers below-normal on E-cores
    VICTORY_THIN_THREADS        = '6'
    VICTORY_LAND_THREADS        = '2'
    VICTORY_PIPELINE_WORKERS    = '4'
    VICTORY_HELPER_PRIORITY     = '1'
    # 5. Phase 3 Sparse Texture Residency & Adaptive Mip-0 Eviction:
    #    - 8 GB RTX 4060 Ti: sparse tiled textures from 512 KiB up + adaptive Mip-0 withholding under pressure
    #      (keeps Mip 1+ crisp and prevents PCIe shared-memory cliff, instead of hard blurring everything to 512px)
    #    - 16 GB RTX 4060 Ti: sparse tiled textures from 1 MiB up + adaptive Mip-0 safety net
    VICTORY_LEVELS_ON_DEMAND    = '1'
    VICTORY_ADAPTIVE_MIPS       = '1'
    VICTORY_LEVELS_MIN_KB       = if ($vramGB -ge 14) { '1024' } else { '512' }
    VICTORY_TEXTURE_MAX         = if ($vramGB -ge 14) { '2048' } else { '1024' }
    # 6. Phase 2 Zero-Shadow Unified Backing (32 GB RAM):
    #    - SEC_COMMIT physical sections + OpenExistingHeapFromFileMapping (0.2 ms, 0 locked working set)
    #    - Renderer Port #1 for 32-bit graphics heap + ReBAR GPU_UPLOAD for WriteCombined buffers (auto-probed)
    VICTORY_PORT_CONSTANTS       = if ($NoZeroShadow) { '0' } else { '1' }
    VICTORY_XMEM_COMMIT_SECTIONS = if ($NoZeroShadow) { '0' } else { '1' }
    VICTORY_ZERO_SHADOW          = if ($NoZeroShadow) { '0' } else { '1' }
    VICTORY_WC_BAR               = if ($NoZeroShadow) { '0' } else { '1' }
    # 7. Keep compute wait intact so character faces never break
    VICTORY_COMPUTE_WAIT_MS      = '5000'
}

foreach ($k in $More.Keys) { $tuned[$k] = $More[$k] }

$zs = if ($NoZeroShadow) { 'Off' } else { 'On (SEC_COMMIT + FileMapping + WC_BAR)' }
Write-Host "[foxhound-rtx4060ti] Detected NVIDIA VRAM: ${vramGB} GB | DLSS=$Dlss | FrameGen=$useFg | DLSS Guard=${guardMb} MB | Slab=On | ZeroShadow=$zs"

$argsHash = @{
    Exe  = $Exe
    Build = $Build
    Res  = $Res
    Dlss = $Dlss
    More = $tuned
}
if ($useFg)       { $argsHash.FrameGen    = $true }
if ($SeriesS)     { $argsHash.SeriesS     = $true }
if ($Fps -gt 0)   { $argsHash.Fps         = $Fps }
if ($PrepareOnly) { $argsHash.PrepareOnly = $true }
if ($NoPrepare)   { $argsHash.NoPrepare   = $true }

& (Join-Path $PSScriptRoot 'play-foxhound.ps1') @argsHash
