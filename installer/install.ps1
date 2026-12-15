param(
  [string]$InstallDir = "$env:LOCALAPPDATA\Programs\QDM",
  [string]$DownloadDir = "$env:USERPROFILE\Downloads\QDM",
  [string]$ExtensionId = "lhgimgbmeigdgpkpkdakgbiplgnjfgei",
  [switch]$SkipBuild,
  [switch]$OpenExtensions
)

$ErrorActionPreference = "Stop"
$root = Split-Path $PSScriptRoot -Parent
$qdmExe = Join-Path $root "target\release\qdm.exe"
$hostExe = Join-Path $root "target\release\qdm-host.exe"
$guiExe = Join-Path $root "target\release\qdm-gui.exe"
$extSrc = Join-Path $root "extension"

function Write-JsonNoBom([string]$Path, $Object) {
  $json = $Object | ConvertTo-Json -Depth 8
  [IO.File]::WriteAllText($Path, $json, (New-Object Text.UTF8Encoding($false)))
}

Write-Host "QDM (Queen Download Manager) installer" -ForegroundColor Cyan
Write-Host "  install dir : $InstallDir"
Write-Host "  download dir: $DownloadDir"
Write-Host "  extension id: $ExtensionId"

if (-not $SkipBuild -and ((-not (Test-Path $qdmExe)) -or (-not (Test-Path $hostExe)) -or (-not (Test-Path $guiExe)))) {
  Write-Host "building release binaries..." -ForegroundColor Yellow
  Push-Location $root
  try { cargo build --release --bins } finally { Pop-Location }
}
if (-not (Test-Path $qdmExe)) { throw "missing $qdmExe (build failed?)" }
if (-not (Test-Path $hostExe)) { throw "missing $hostExe (build failed?)" }
if (-not (Test-Path $guiExe)) { throw "missing $guiExe (build failed?)" }
if (-not (Test-Path (Join-Path $extSrc "manifest.json"))) { throw "missing extension\manifest.json" }

# 1. Install binaries and extension
New-Item -ItemType Directory -Force $InstallDir | Out-Null
New-Item -ItemType Directory -Force $DownloadDir | Out-Null
Copy-Item $qdmExe $InstallDir -Force
Copy-Item $hostExe $InstallDir -Force
Copy-Item $guiExe $InstallDir -Force

$extDst = Join-Path $InstallDir "extension"
if (Test-Path $extDst) { Remove-Item $extDst -Recurse -Force }
Copy-Item $extSrc $extDst -Recurse -Force

# Also update legacy %LOCALAPPDATA%\Programs\rdm\extension if present so an
# already-loaded unpacked extension updates on reload without re-picking folder.
$legacyExt = "$env:LOCALAPPDATA\Programs\rdm\extension"
if (Test-Path $legacyExt) {
  Copy-Item "$extSrc\*" $legacyExt -Recurse -Force
  Write-Host "  synced legacy extension dir: $legacyExt"
}

# 2. Native host config (next to qdm-host.exe)
$hostCfg = [ordered]@{
  rdm_exe         = (Join-Path $InstallDir "qdm.exe")
  download_dir    = $DownloadDir
  connections     = 16
  allowed_origins = @("chrome-extension://$ExtensionId/")
}
Write-JsonNoBom (Join-Path $InstallDir "host.json") $hostCfg

# 3. Native messaging manifest
$manifestPath = Join-Path $InstallDir "native\com.rdm.host.json"
New-Item -ItemType Directory -Force (Split-Path $manifestPath) | Out-Null
$manifest = [ordered]@{
  name            = "com.rdm.host"
  description     = "QDM (Queen Download Manager) native messaging host"
  path            = (Join-Path $InstallDir "qdm-host.exe")
  type            = "stdio"
  allowed_origins = @("chrome-extension://$ExtensionId/")
}
Write-JsonNoBom $manifestPath $manifest

# 4. Register for Chromium-family browsers (per-user)
$vendors = @(
  "Software\Google\Chrome\NativeMessagingHosts",
  "Software\Microsoft\Edge\NativeMessagingHosts",
  "Software\Chromium\NativeMessagingHosts",
  "Software\BraveSoftware\Brave-Browser\NativeMessagingHosts"
)
foreach ($v in $vendors) {
  $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("$v\com.rdm.host")
  $key.SetValue("", $manifestPath)
  $key.Close()
  Write-Host "  registered: HKCU\$v\com.rdm.host"
}

# 5. PATH
$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (-not $userPath) { $userPath = "" }
if ($userPath -notlike "*$InstallDir*") {
  $newPath = ($userPath.TrimEnd(";") + ";" + $InstallDir).TrimStart(";")
  [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
  Write-Host "  added to user PATH: $InstallDir"
} else {
  Write-Host "  already on user PATH"
}
$env:Path = "$InstallDir;" + $env:Path

# 6. Start Menu shortcut (+ clean old rdm shortcuts)
$startMenu = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs"
New-Item -ItemType Directory -Force $startMenu | Out-Null
foreach ($old in @("rdm.lnk", "rdm Download.lnk", "rdm - Load browser extension.lnk")) {
  $oldPath = Join-Path $startMenu $old
  if (Test-Path $oldPath) { Remove-Item $oldPath -Force -ErrorAction SilentlyContinue }
}

$lnkPath = Join-Path $startMenu "QDM (Queen Download Manager).lnk"
$ws = New-Object -ComObject WScript.Shell
$lnk = $ws.CreateShortcut($lnkPath)
$lnk.TargetPath = (Join-Path $InstallDir "qdm-gui.exe")
$lnk.WorkingDirectory = $InstallDir
$lnk.IconLocation = "$InstallDir\qdm-gui.exe,0"
$lnk.Description = "QDM — Queen Download Manager"
$lnk.Save()
Write-Host "  start menu: $lnkPath"

# 7. Verify
Write-Host ""
Write-Host "verification" -ForegroundColor Cyan
Write-Host "  qdm.exe      : $(Test-Path (Join-Path $InstallDir 'qdm.exe'))"
Write-Host "  qdm-gui.exe  : $(Test-Path (Join-Path $InstallDir 'qdm-gui.exe'))"
Write-Host "  qdm-host.exe : $(Test-Path (Join-Path $InstallDir 'qdm-host.exe'))"
Write-Host "  extension    : $(Test-Path (Join-Path $extDst 'manifest.json'))"
