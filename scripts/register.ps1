param(
    [string]$DllPath = (Join-Path $PSScriptRoot "..\target\release\uac1_asio.dll"),
    [switch]$Build
)

$ErrorActionPreference = "Stop"

$isAdmin = ([Security.Principal.WindowsPrincipal] [Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)
if (-not $isAdmin) {
    Write-Error "Administrator privileges are required to register a COM/ASIO driver. Re-run in an elevated PowerShell."
    exit 1
}

if ($Build) {
    Write-Host "Building release workspace..."
    Push-Location (Join-Path $PSScriptRoot "..")
    try {
        cargo build --release --workspace
        if ($LASTEXITCODE -ne 0) {
            Write-Error "cargo build --release --workspace failed with exit code $LASTEXITCODE."
            exit $LASTEXITCODE
        }
    } finally {
        Pop-Location
    }
}

$resolved = Resolve-Path -Path $DllPath -ErrorAction Stop
$panelPath = Join-Path (Split-Path -Parent $resolved.Path) "uac1-panel.exe"

Write-Host "Registering $($resolved.Path) ..."
$proc = Start-Process -FilePath "regsvr32.exe" -ArgumentList @("/s", "`"$($resolved.Path)`"") -Wait -PassThru
if ($proc.ExitCode -ne 0) {
    Write-Error "regsvr32 failed with exit code $($proc.ExitCode)."
    exit $proc.ExitCode
}

$clsid = "{9D4B6E1A-3C7F-4A28-9E51-7F2B8C4D10A2}"
$asioKey = "HKLM:\SOFTWARE\ASIO\UAC1 ASIO"
$inprocKey = "HKLM:\SOFTWARE\Classes\CLSID\$clsid\InprocServer32"

Write-Host "`nRegistered ASIO key:"
Get-ItemProperty -Path $asioKey | Select-Object CLSID, Description | Format-List

Write-Host "Registered COM InprocServer32 key:"
Get-ItemProperty -Path $inprocKey | Select-Object '(default)', ThreadingModel | Format-List

if (Test-Path $panelPath) {
    Write-Host "Control Panel found: $panelPath"
} else {
    Write-Warning "Control Panel not found next to DLL ($panelPath). Run 'cargo build --release -p uac1-panel' so Ableton's Hardware Setup button can launch it."
}

Write-Host "SUCCESS: 'UAC1 ASIO' is registered and ready for Ableton Live and other x64 DAWs."
