#Requires -RunAsAdministrator
# Installs the read-only ext4 driver and its auto-mount service.
# WinFsp must already be installed. Undo with uninstall.ps1.
$ErrorActionPreference = 'Stop'

$source = Join-Path $PSScriptRoot 'ext4.exe'
$target = Join-Path $env:ProgramFiles 'ext4-win-driver'
$exe = Join-Path $target 'ext4.exe'
$classKey = 'HKLM:\SOFTWARE\WOW6432Node\WinFsp\Services\ext4-mount'

$winfsp = (Get-ItemProperty 'HKLM:\SOFTWARE\WOW6432Node\WinFsp' -ErrorAction SilentlyContinue).InstallDir
if (-not $winfsp -or -not (Test-Path (Join-Path $winfsp 'bin\launchctl-x64.exe'))) {
    throw 'WinFsp is not installed. Install it first, then run this again.'
}
if ((Get-Service ExtFsWatcher -ErrorAction SilentlyContinue) -or (Test-Path $target)) {
    throw 'An ext4-win-driver install already exists. Remove it first.'
}

# The service runs as SYSTEM, so refuse a binary that is not the one built.
$expected = (Get-Content (Join-Path $PSScriptRoot 'ext4.exe.sha256') -TotalCount 1).Trim()
if ((Get-FileHash $source -Algorithm SHA256).Hash -ne $expected) {
    throw 'ext4.exe does not match ext4.exe.sha256.'
}

New-Item -ItemType Directory -Path $target | Out-Null
Copy-Item $source $exe

New-Item -Path $classKey -Force | Out-Null
Set-ItemProperty $classKey Executable $exe
Set-ItemProperty $classKey CommandLine 'mount %2 --drive %1 --part %3 --ro'
Set-ItemProperty $classKey WorkDirectory $target
# Only SYSTEM and Administrators may start, stop or list mounts.
Set-ItemProperty $classKey Security 'D:P(A;;RPWPLC;;;SY)(A;;RPWPLC;;;BA)'
Set-ItemProperty $classKey JobControl 1 -Type DWord
Set-ItemProperty $classKey Credentials 0 -Type DWord

New-Service -Name ExtFsWatcher -BinaryPathName "`"$exe`" service" -StartupType Automatic `
    -DisplayName 'ext4 auto-mount watcher (read-only)' `
    -Description 'Mounts ext4 partitions read-only through WinFsp.' | Out-Null
Start-Service ExtFsWatcher
Write-Host 'Installed. ext4 partitions will appear as read-only drives.'
