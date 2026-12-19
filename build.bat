@echo off
setlocal DisableDelayedExpansion

set "PROJECT_ROOT=%~dp0"
cd /d "%PROJECT_ROOT%"
set "CACHE_ROOT=%WINOPTIMIZER_CACHE_ROOT%"
if not defined CACHE_ROOT if defined RUNNER_TEMP set "CACHE_ROOT=%RUNNER_TEMP%\WinOptimizer"
if not defined CACHE_ROOT if defined LOCALAPPDATA set "CACHE_ROOT=%LOCALAPPDATA%\WinOptimizer\build-cache"
if not defined CACHE_ROOT set "CACHE_ROOT=%TEMP%\WinOptimizer"
if defined WINOPTIMIZER_TARGET_DIR (
    set "CARGO_TARGET_DIR=%WINOPTIMIZER_TARGET_DIR%"
) else (
    set "CARGO_TARGET_DIR=%CACHE_ROOT%\cargo-target"
)

:: Defaults
set "PROFILE=release-fast"
set "CLEAN_FIRST="
set "CHECK_ONLY="
set "NIGHTLY="
set "FRONTEND_ONLY="
set "MSI_ONLY="
set "SHOW_STATS="

:: Parse flags
:parse
if "%~1"=="" goto :dispatch
if /i "%~1"=="--clean"       (set "CLEAN_FIRST=1" & shift & goto :parse)
if /i "%~1"=="--release"     (set "PROFILE=release" & shift & goto :parse)
if /i "%~1"=="--dev"         (set "PROFILE=dev" & shift & goto :parse)
if /i "%~1"=="--check"       (set "CHECK_ONLY=1" & shift & goto :parse)
if /i "%~1"=="--nightly"     (set "NIGHTLY=1" & shift & goto :parse)
if /i "%~1"=="--frontend"    (set "FRONTEND_ONLY=1" & shift & goto :parse)
if /i "%~1"=="--msi"        (set "MSI_ONLY=1" & shift & goto :parse)
if /i "%~1"=="--stats"       (set "SHOW_STATS=1" & shift & goto :parse)
if /i "%~1"=="-h"            goto :help
if /i "%~1"=="--help"        goto :help
echo Unknown flag: %~1 && exit /b 1

:: Help
:help
echo.
echo   build.bat [flags]
echo.
echo   Missing build prerequisites are installed automatically.
echo.
echo   Inner loop
echo   npm run tauri dev     Vite HMR + cargo --profile dev. Use this for 1-2 line edits.
echo   cargo run --manifest-path src-tauri\Cargo.toml
echo   Do not use npm run build / release-fast for inner edits. Those are packaged smoke only.
echo.
echo   Modes
echo   (default)      Incremental release-fast build for packaged smoke only
echo   --release      Full optimized build (lto + single codegen unit)
echo   --dev          Debug build (fastest compile, no optimizations)
echo   --check        cargo check only - verify code compiles (fastest)
echo   --frontend     Build frontend only (.build\frontend)
echo   --msi          Unavailable in this public edition
echo.
echo   Options
echo   --clean        Remove target dir before building (fresh start)
echo   --nightly      Use nightly toolchain with -Z threads=0
echo   --stats        Show sccache hit/miss stats after build
echo.
echo   Cache root: %CACHE_ROOT%
echo   Target root: %CARGO_TARGET_DIR%
echo   Override the cache root with WINOPTIMIZER_CACHE_ROOT when needed.
echo   Override target root with WINOPTIMIZER_TARGET_DIR for reproducible benchmarks.
echo.
echo   Profiles
echo   dev           opt=0  line tables for application code
echo   release-fast  opt=2  incremental application code, 256 codegen units
echo   release       opt=3  single codegen unit, full LTO
echo.
exit /b 0

:dispatch
if defined MSI_ONLY if not defined FRONTEND_ONLY (
    echo MSI packaging sources are absent from this public edition.
    exit /b 1
)
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%PROJECT_ROOT%scripts\build.ps1"
exit /b %errorlevel%
