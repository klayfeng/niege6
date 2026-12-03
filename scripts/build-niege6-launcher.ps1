# Compiles launcher\Niege6Launcher.cs into target\launcher\Niege6Launcher.exe
# using Windows' built-in .NET Framework 4.x C# compiler (no extra SDK required).
#
# Usage:
#   .\scripts\build-niege6-launcher.ps1
#   .\scripts\build-niege6-launcher.ps1 -Run
param([switch]$Run)
$ErrorActionPreference = 'Stop'

$repo = Split-Path $PSScriptRoot -Parent
$csc = Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
if (-not (Test-Path -LiteralPath $csc)) {
    throw "No $csc (.NET Framework 4.x compiler not found)."
}

$src = Join-Path $repo 'launcher\Niege6Launcher.cs'
if (-not (Test-Path -LiteralPath $src)) {
    throw "Source not found: $src"
}

$outDir = Join-Path $repo 'target\launcher'
New-Item -ItemType Directory -Force -Path $outDir | Out-Null
$exe = Join-Path $outDir 'Niege6Launcher.exe'

& $csc -nologo -target:winexe -platform:x64 -optimize+ -codepage:65001 -utf8output `
    "-out:$exe" `
    -r:System.dll -r:System.Drawing.dll -r:System.Windows.Forms.dll `
    $src

if ($LASTEXITCODE -ne 0) {
    throw "Failed to compile $src (exit code $LASTEXITCODE)"
}

Write-Host "Built $exe"

if ($Run) {
    Start-Process -FilePath $exe -WorkingDirectory $repo
}
