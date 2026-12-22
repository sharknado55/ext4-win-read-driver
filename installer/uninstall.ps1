#Requires -RunAsAdministrator
# Removes what install.ps1 added. WinFsp is left installed.
$ErrorActionPreference = 'Stop'

$target = Join-Path $env:ProgramFiles 'ext4-win-driver'
$classKey = 'HKLM:\SOFTWARE\WOW6432Node\WinFsp\Services\ext4-mount'

$service = Get-Service ExtFsWatcher -ErrorAction SilentlyContinue
if ($service -and $service.DisplayName -notlike '*(read-only)') {
    throw 'This is the original ext4-win-driver, not the read-only one. Remove it in Apps & Features.'
}
if ($service) {
    # Stopping the service also unmounts its drives.
    Stop-Service ExtFsWatcher
    & sc.exe delete ExtFsWatcher | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "sc.exe delete failed: $LASTEXITCODE" }
}
if (Test-Path $classKey) { Remove-Item $classKey -Recurse }

$exe = Join-Path $target 'ext4.exe'
for ($i = 0; (Test-Path $exe) -and $i -lt 10; $i++) {
    try { Remove-Item $exe } catch { Start-Sleep -Seconds 1 }
}
if (Test-Path $exe) { throw "$exe is still in use. Restart Windows and run this again." }
# Removes the folder only if nothing else is in it.
if ((Test-Path $target) -and -not (Get-ChildItem $target -Force)) { Remove-Item $target }
Write-Host 'Uninstalled.'
