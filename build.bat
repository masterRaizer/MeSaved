@echo off
rem ---------------------------------------------------------------------------
rem  MeSaved - build, test and package script (Windows 10/11, x64)
rem
rem  Builds both editions from the one Cargo package:
rem      dist\MeSaved-Chromium.exe   Chromium launcher with the egui manager
rem      dist\MeSaved-Gecko.exe      standalone Firefox ESR (Gecko) browser
rem
rem  Requires:  Rust (rustup, stable, x86_64-pc-windows-msvc toolchain)
rem             Visual Studio Build Tools with "Desktop development with C++"
rem             (MSVC linker + Windows 10/11 SDK, which provides rc.exe for
rem             embedding the icon and manifest).
rem
rem  Steps:     1. cargo test                      (shared core + both editions)
rem             2. cargo build --release --bins
rem             3. copy both executables into dist\
rem             4. run --self-test on both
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
echo === [2/4] cargo build --release --bins ====================================
cargo build --release --bins
if errorlevel 1 (
    echo [ERROR] Release build failed.
    exit /b 1
)

echo.
echo === [3/4] Packaging dist\ =================================================
if not exist "dist" mkdir "dist"
call :package mesaved-chromium MeSaved-Chromium
if errorlevel 1 exit /b 1
call :package mesaved-gecko MeSaved-Gecko
if errorlevel 1 exit /b 1

echo.
echo === [4/4] Self-tests ======================================================
call :selftest MeSaved-Chromium
if errorlevel 1 exit /b 1
call :selftest MeSaved-Gecko
if errorlevel 1 exit /b 1

echo.
echo ===========================================================================
echo  Build OK:  %CD%\dist\MeSaved-Chromium.exe
echo             %CD%\dist\MeSaved-Gecko.exe
echo ===========================================================================
endlocal
exit /b 0

rem --- :package <cargo bin name> <dist name> ---------------------------------
:package
if not exist "target\release\%~1.exe" (
    echo [ERROR] target\release\%~1.exe was not produced.
    exit /b 1
)
copy /Y "target\release\%~1.exe" "dist\%~2.exe" >nul
if errorlevel 1 (
    echo [ERROR] Could not copy the executable to dist\%~2.exe
    echo         ^(is %~2 still running?^)
    exit /b 1
)
echo Copied to dist\%~2.exe
exit /b 0

rem --- :selftest <dist name> --------------------------------------------------
rem Both editions are GUI-subsystem executables; "start /wait" makes cmd wait
rem for them and propagate the exit code. The report is attached to this
rem console and also written to dist\<name>-selftest.log.
:selftest
echo --- dist\%~1.exe --self-test
start "" /wait /b "dist\%~1.exe" --self-test
set "SELFTEST_RC=%ERRORLEVEL%"
if not "%SELFTEST_RC%"=="0" (
    echo [ERROR] %~1 self-test failed with exit code %SELFTEST_RC%.
    if exist "dist\%~1-selftest.log" type "dist\%~1-selftest.log"
    exit /b %SELFTEST_RC%
)
exit /b 0
