@echo off
setlocal EnableExtensions

echo === UAC1 ASIO Driver Uninstaller ===
echo.

net session >nul 2>&1
if errorlevel 1 (
    echo [ERROR] Administrator privileges are required.
    echo Right-click uninstall.cmd and select "Run as administrator".
    echo.
    if not defined CI pause
    exit /b 1
)

set "BASE_PF=%ProgramW6432%"
if not defined BASE_PF set "BASE_PF=%ProgramFiles%"
set "INSTALL_DIR=%BASE_PF%\uac1-asio"

set "REGSVR=%SystemRoot%\System32\regsvr32.exe"
if exist "%SystemRoot%\Sysnative\regsvr32.exe" set "REGSVR=%SystemRoot%\Sysnative\regsvr32.exe"

set "TARGET_DLL=%INSTALL_DIR%\uac1_asio.dll"
if not exist "%TARGET_DLL%" (
    if exist "%~dp0uac1_asio.dll" set "TARGET_DLL=%~dp0uac1_asio.dll"
)

if exist "%TARGET_DLL%" (
    echo Unregistering "%TARGET_DLL%" ...
    "%REGSVR%" /u /s "%TARGET_DLL%"
    if errorlevel 1 (
        echo [ERROR] regsvr32 /u failed with exit code %errorlevel%.
        echo Close all DAWs and UAC1 ASIO Control Panel, then retry.
        echo.
        if not defined CI pause
        exit /b 1
    )
) else (
    echo [WARN] uac1_asio.dll not found in "%INSTALL_DIR%" or next to this script. Skipping regsvr32 /u.
)

set "LOCKED=0"
if exist "%INSTALL_DIR%\uac1_asio.dll" (
    del /f /q "%INSTALL_DIR%\uac1_asio.dll" >nul 2>&1
    if exist "%INSTALL_DIR%\uac1_asio.dll" (
        echo [WARN] Could not remove "%INSTALL_DIR%\uac1_asio.dll" ^(file is in use^). Close all DAWs and delete it manually.
        set "LOCKED=1"
    )
)

if exist "%INSTALL_DIR%\uac1-panel.exe" (
    del /f /q "%INSTALL_DIR%\uac1-panel.exe" >nul 2>&1
    if exist "%INSTALL_DIR%\uac1-panel.exe" (
        echo [WARN] Could not remove "%INSTALL_DIR%\uac1-panel.exe" ^(file is in use^). Close UAC1 ASIO Control Panel and delete it manually.
        set "LOCKED=1"
    )
)

if exist "%INSTALL_DIR%" rd "%INSTALL_DIR%" 2>nul

set "CLSID={9D4B6E1A-3C7F-4A28-9E51-7F2B8C4D10A2}"
set "STILL_REG=0"
reg query "HKLM\SOFTWARE\ASIO\UAC1 ASIO" >nul 2>&1
if not errorlevel 1 (
    echo [ERROR] Registry key "HKLM\SOFTWARE\ASIO\UAC1 ASIO" still exists.
    set "STILL_REG=1"
)

reg query "HKLM\SOFTWARE\Classes\CLSID\%CLSID%" >nul 2>&1
if not errorlevel 1 (
    echo [ERROR] Registry key "HKLM\SOFTWARE\Classes\CLSID\%CLSID%" still exists.
    set "STILL_REG=1"
)

if "%STILL_REG%"=="1" (
    echo.
    if not defined CI pause
    exit /b 1
)

echo.
if "%LOCKED%"=="1" (
    echo [DONE WITH WARNINGS] Registry entries removed, but some files were locked.
) else (
    echo [SUCCESS] UAC1 ASIO has been cleanly unregistered and removed.
)
echo Note: Your settings file at "%%APPDATA%%\uac1-asio\config.json" was kept in case you reinstall later.
echo.
if not defined CI pause
exit /b 0
