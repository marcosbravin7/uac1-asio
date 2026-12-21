@echo off
setlocal EnableExtensions

echo === UAC1 ASIO Driver Installer ===
echo.

net session >nul 2>&1
if errorlevel 1 (
    echo [ERROR] Administrator privileges are required.
    echo Right-click install.cmd and select "Run as administrator".
    echo.
    if not defined CI pause
    exit /b 1
)

set "SCRIPT_DIR=%~dp0"
set "SRC_DLL=%SCRIPT_DIR%uac1_asio.dll"
set "SRC_PANEL=%SCRIPT_DIR%uac1-panel.exe"

if not exist "%SRC_DLL%" (
    echo [ERROR] Missing "%SRC_DLL%".
    echo Extract the full release zip before running install.cmd.
    echo.
    if not defined CI pause
    exit /b 1
)

if not exist "%SRC_PANEL%" (
    echo [ERROR] Missing "%SRC_PANEL%".
    echo Extract the full release zip before running install.cmd.
    echo.
    if not defined CI pause
    exit /b 1
)

set "BASE_PF=%ProgramW6432%"
if not defined BASE_PF set "BASE_PF=%ProgramFiles%"
set "INSTALL_DIR=%BASE_PF%\uac1-asio"

set "REGSVR=%SystemRoot%\System32\regsvr32.exe"
if exist "%SystemRoot%\Sysnative\regsvr32.exe" set "REGSVR=%SystemRoot%\Sysnative\regsvr32.exe"

if not exist "%INSTALL_DIR%" (
    mkdir "%INSTALL_DIR%"
    if errorlevel 1 (
        echo [ERROR] Failed to create "%INSTALL_DIR%".
        echo.
        if not defined CI pause
        exit /b 1
    )
)

echo Copying driver files to "%INSTALL_DIR%" ...
copy /y "%SRC_DLL%" "%INSTALL_DIR%\uac1_asio.dll" >nul
if errorlevel 1 goto :copy_failed

copy /y "%SRC_PANEL%" "%INSTALL_DIR%\uac1-panel.exe" >nul
if errorlevel 1 goto :copy_failed

echo Registering "%INSTALL_DIR%\uac1_asio.dll" ...
"%REGSVR%" /s "%INSTALL_DIR%\uac1_asio.dll"
if errorlevel 1 (
    echo [ERROR] regsvr32 failed with exit code %errorlevel%.
    echo.
    if not defined CI pause
    exit /b 1
)

set "CLSID={9D4B6E1A-3C7F-4A28-9E51-7F2B8C4D10A2}"
reg query "HKLM\SOFTWARE\ASIO\UAC1 ASIO" >nul 2>&1
if errorlevel 1 (
    echo [ERROR] Expected registry key "HKLM\SOFTWARE\ASIO\UAC1 ASIO" was not found after registration.
    echo.
    if not defined CI pause
    exit /b 1
)

reg query "HKLM\SOFTWARE\Classes\CLSID\%CLSID%\InprocServer32" >nul 2>&1
if errorlevel 1 (
    echo [ERROR] Expected registry key "HKLM\SOFTWARE\Classes\CLSID\%CLSID%\InprocServer32" was not found after registration.
    echo.
    if not defined CI pause
    exit /b 1
)

echo.
echo [SUCCESS] UAC1 ASIO is installed and registered.
echo   Location: %INSTALL_DIR%
echo   ASIO Key: HKLM\SOFTWARE\ASIO\UAC1 ASIO
echo.
echo Next steps:
echo   1. Open your 64-bit DAW (Ableton Live, REAPER, FL Studio, etc.).
echo   2. Choose Driver Type: ASIO, Device: UAC1 ASIO.
echo   3. Click Hardware Setup / ASIO Configuration to open the Control Panel.
echo.
if not defined CI pause
exit /b 0

:copy_failed
echo.
echo [ERROR] Failed to copy one or more files into "%INSTALL_DIR%".
echo Close all DAWs and UAC1 ASIO Control Panel, then run install.cmd again.
echo.
if not defined CI pause
exit /b 1
