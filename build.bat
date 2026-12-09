@echo off
rem ---------------------------------------------------------------------------
rem  MeSaved - build, test and package script (Windows 10/11, x64)
rem
rem  Requires:  Rust (rustup, stable, x86_64-pc-windows-msvc toolchain)
rem             Visual Studio Build Tools with "Desktop development with C++"
rem             (MSVC linker + Windows 10/11 SDK, which provides rc.exe for
rem             embedding the icon and manifest).
rem
rem  Steps:     1. cargo test
rem             2. cargo build --release
rem             3. copy target\release\mesaved.exe  ->  dist\MeSaved.exe
rem             4. dist\MeSaved.exe --self-test
rem ---------------------------------------------------------------------------
setlocal EnableExtensions
cd /d "%~dp0"

where cargo >nul 2>&1
if errorlevel 1 (
    echo [ERROR] cargo was not found on PATH.
    echo         Install Rust from https://rustup.rs and re-open this terminal.
    exit /b 1
)

echo.
echo === [1/4] cargo test ======================================================
cargo test
if errorlevel 1 (
    echo [ERROR] Unit tests failed.
    exit /b 1
)

echo.
echo === [2/4] cargo build --release ===========================================
cargo build --release
if errorlevel 1 (
    echo [ERROR] Release build failed.
    exit /b 1
)

echo.
echo === [3/4] Packaging dist\MeSaved.exe ======================================
if not exist "target\release\mesaved.exe" (
    echo [ERROR] target\release\mesaved.exe was not produced.
    exit /b 1
)
if not exist "dist" mkdir "dist"
copy /Y "target\release\mesaved.exe" "dist\MeSaved.exe" >nul
if errorlevel 1 (
    echo [ERROR] Could not copy the executable to dist\MeSaved.exe
    echo         ^(is MeSaved still running?^)
    exit /b 1
)
echo Copied to dist\MeSaved.exe

echo.
echo === [4/4] dist\MeSaved.exe --self-test ====================================
rem MeSaved is a GUI-subsystem executable; "start /wait" makes cmd wait for it
rem and propagate its exit code.  Output is attached to this console and also
rem written to dist\MeSaved-selftest.log.
start "" /wait /b "dist\MeSaved.exe" --self-test
set "SELFTEST_RC=%ERRORLEVEL%"
if not "%SELFTEST_RC%"=="0" (
    echo [ERROR] Self-test failed with exit code %SELFTEST_RC%.
    if exist "dist\MeSaved-selftest.log" type "dist\MeSaved-selftest.log"
    exit /b %SELFTEST_RC%
)

echo.
echo ===========================================================================
echo  Build OK:  %CD%\dist\MeSaved.exe
echo ===========================================================================
endlocal
exit /b 0
