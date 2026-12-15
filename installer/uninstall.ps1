param(
  [string]$InstallDir = "$env:LOCALAPPDATA\Programs\QDM",
  [switch]$RemoveDownloads
)

$ErrorActionPreference = "Continue"

Get-Process qdm-gui -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue

# Launch-at-startup entry (+ Task Manager approval flag)
foreach ($k in @(
    "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run",
    "HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"
  )) {
  if (Get-ItemProperty -Path $k -Name "QDM" -ErrorAction SilentlyContinue) {
    Remove-ItemProperty -Path $k -Name "QDM" -ErrorAction SilentlyContinue
    Write-Host "removed startup entry ($k)"
  }
}

$vendors = @(
  "Software\Google\Chrome\NativeMessagingHosts",
  "Software\Microsoft\Edge\NativeMessagingHosts",
  "Software\Chromium\NativeMessagingHosts",
  "Software\BraveSoftware\Brave-Browser\NativeMessagingHosts"
)
foreach ($v in $vendors) {
  $path = "HKCU:\$v\com.rdm.host"
  if (Test-Path $path) {
    Remove-Item $path -Recurse -Force -ErrorAction SilentlyContinue
    Write-Host "removed $path"
  }
}

$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
if ($userPath -and $userPath -like "*$InstallDir*") {
  $parts = $userPath.Split(";") | Where-Object { $_ -and ($_ -ne $InstallDir) }
  [Environment]::SetEnvironmentVariable("Path", ($parts -join ";"), "User")
  Write-Host "removed $InstallDir from user PATH"
}

foreach ($name in @("QDM (Queen Download Manager).lnk", "rdm Download.lnk")) {
  $lnk = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\$name"
  if (Test-Path $lnk) { Remove-Item $lnk -Force; Write-Host "removed start menu shortcut $name" }
}

if (Test-Path $InstallDir) {
  Remove-Item $InstallDir -Recurse -Force -ErrorAction SilentlyContinue
  Write-Host "removed $InstallDir"
}

if ($RemoveDownloads) {
  $dl = Join-Path $env:USERPROFILE "Downloads\rdm"
  if (Test-Path $dl) { Remove-Item $dl -Recurse -Force; Write-Host "removed $dl" }
}

Write-Host ""
Write-Host "Remove the extension in edge://extensions (or chrome://extensions) if it is still loaded."
