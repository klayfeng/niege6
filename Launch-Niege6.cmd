@echo off
setlocal EnableExtensions
set "REPO=%~dp0"
set "EXE=%REPO%target\launcher\Niege6Launcher.exe"
set "SRC=%REPO%launcher\Niege6Launcher.cs"

set "NEED_BUILD=0"
if not exist "%EXE%" set "NEED_BUILD=1"
if "%NEED_BUILD%"=="0" (
    powershell -NoProfile -ExecutionPolicy Bypass -Command "if ((Get-Item -LiteralPath '%SRC%').LastWriteTimeUtc -gt (Get-Item -LiteralPath '%EXE%').LastWriteTimeUtc) { exit 1 } else { exit 0 }"
    if errorlevel 1 set "NEED_BUILD=1"
)

if "%NEED_BUILD%"=="1" (
    echo [Niege6] Building GUI launcher...
    powershell -NoProfile -ExecutionPolicy Bypass -File "%REPO%scripts\build-niege6-launcher.ps1"
    if errorlevel 1 (
        echo [Niege6] Build failed.
        pause
        exit /b 1
    )
)

start "" "%EXE%"
exit /b 0
