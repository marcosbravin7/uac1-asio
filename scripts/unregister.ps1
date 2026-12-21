param(
    [string]$DllPath = (Join-Path $PSScriptRoot "..\target\release\uac1_asio.dll")
)

$ErrorActionPreference = "Stop"

$isAdmin = ([Security.Principal.WindowsPrincipal] [Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)
if (-not $isAdmin) {
    Write-Error "Administrator privileges are required to unregister a COM/ASIO driver. Re-run in an elevated PowerShell."
    exit 1
}

$resolved = Resolve-Path -Path $DllPath -ErrorAction Stop
Write-Host "Unregistering $resolved ..."
$proc = Start-Process -FilePath "regsvr32.exe" -ArgumentList @("/u", "/s", "`"$($resolved.Path)`"") -Wait -PassThru
if ($proc.ExitCode -ne 0) {
    Write-Error "regsvr32 /u failed with exit code $($proc.ExitCode)."
    exit $proc.ExitCode
}

$clsid = "{9D4B6E1A-3C7F-4A28-9E51-7F2B8C4D10A2}"
$asioExists = Test-Path "HKLM:\SOFTWARE\ASIO\UAC1 ASIO"
$clsidExists = Test-Path "HKLM:\SOFTWARE\Classes\CLSID\$clsid"

if ($asioExists -or $clsidExists) {
    Write-Warning "Some registry keys remain (ASIO=$asioExists, CLSID=$clsidExists)."
    exit 1
}

Write-Host "SUCCESS: 'UAC1 ASIO' has been cleanly unregistered."
