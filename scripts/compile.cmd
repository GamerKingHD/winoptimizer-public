@echo off
setlocal DisableDelayedExpansion
if not defined PROJECT_ROOT exit /b 1
if defined FRONTEND_ONLY (
    call npm.cmd run build:frontend
    exit /b
)

:: sccache
:: Keep compiler cache outside the checkout and bounded by sccache.
set "SCCACHE_DIR=%CACHE_ROOT%\sccache"
set "SCCACHE_CACHE_SIZE=10G"
if not exist "%CACHE_ROOT%" mkdir "%CACHE_ROOT%"
if errorlevel 1 goto :fail
if not exist "%CARGO_TARGET_DIR%" mkdir "%CARGO_TARGET_DIR%"
if errorlevel 1 goto :fail
if not exist "%SCCACHE_DIR%" mkdir "%SCCACHE_DIR%"
if errorlevel 1 goto :fail

echo.
echo === WinOptimizer build ===
echo Profile: %PROFILE%
if "%NIGHTLY%"=="1"    echo Frontend: nightly parallel
if "%CLEAN_FIRST%"=="1" echo Mode:    clean build

:: Clean (opt-in)
if "%CLEAN_FIRST%"=="1" (
    echo.
    echo [clean] Removing target dir for fresh build...
    if exist "%CARGO_TARGET_DIR%" rmdir /S /Q "%CARGO_TARGET_DIR%"
    if exist dist rmdir /S /Q dist
)

:: Frontend
echo.
echo [1/2] Building frontend...
call npm.cmd run build:frontend
if errorlevel 1 goto :fail

:: Ensure clean dist dir
if not "%CHECK_ONLY%"=="1" (
    if exist dist rmdir /S /Q dist
    mkdir dist
)

:: Cargo build. PowerShell selected the requested Rust toolchain on PATH.
set "ACTION=build"
if defined CHECK_ONLY set "ACTION=check"
if defined NIGHTLY set "RUSTFLAGS=-Z threads=0"
echo.
echo [2/2] cargo %ACTION% --profile %PROFILE%
cargo.exe %ACTION% --locked --manifest-path src-tauri\Cargo.toml --profile %PROFILE% --target-dir "%CARGO_TARGET_DIR%"
if errorlevel 1 goto :fail

:: Stats
if "%SHOW_STATS%"=="1" (
    echo.
    echo --- sccache stats ---
    sccache --show-stats 2>nul || echo sccache not found
)

:: Skip copy for check-only
if "%CHECK_ONLY%"=="1" (
    echo.
    echo Check passed. No binary produced.
    exit /b 0
)

:: Copy output
echo.
if "%PROFILE%"=="dev" (
    copy /Y "%CARGO_TARGET_DIR%\debug\winoptimizer.exe" dist\winoptimizer.exe > nul
) else if "%PROFILE%"=="release-fast" (
    copy /Y "%CARGO_TARGET_DIR%\release-fast\winoptimizer.exe" dist\winoptimizer.exe > nul
) else (
    copy /Y "%CARGO_TARGET_DIR%\release\winoptimizer.exe" dist\winoptimizer.exe > nul
)
if errorlevel 1 goto :fail

echo Portable executable: dist\winoptimizer.exe
echo Build complete.
exit /b 0

:: Failure
:fail
set "EXIT_CODE=%ERRORLEVEL%"
echo Build FAILED (exit code %EXIT_CODE%)
exit /b %EXIT_CODE%
