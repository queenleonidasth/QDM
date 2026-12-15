param(
  [int]$Port = 8770,
  [int]$SizeMB = 64,
  [int]$ThrottleMs = 10,
  [switch]$KeepServer
)

$ErrorActionPreference = 'Continue'
$here = $PSScriptRoot
$root = Join-Path $here 'tmp'
$outDir = Join-Path $here 'out'
$log = Join-Path $here 'origin.log'
$rdm = Join-Path (Split-Path $here -Parent) 'target\release\rdm.exe'

New-Item -ItemType Directory -Force $root | Out-Null
New-Item -ItemType Directory -Force $outDir | Out-Null

if (-not (Test-Path $rdm)) { throw "rdm not built: $rdm" }

# --- test asset -------------------------------------------------------------
$file = Join-Path $root 'test.bin'
$want = [int64]$SizeMB * 1MB
if (-not (Test-Path $file) -or (Get-Item $file).Length -ne $want) {
  "creating $SizeMB MiB test asset..."
  $buf = New-Object byte[] 1048576
  (New-Object Random 424242).NextBytes($buf)
  $fs = [IO.File]::Create($file)
  for ($i = 0; $i -lt $SizeMB; $i++) { $fs.Write($buf, 0, $buf.Length) }
  $fs.Close()
}
$ref = (Get-FileHash $file -Algorithm SHA256).Hash
"asset: $SizeMB MiB  sha256=${ref}"

# --- origin -----------------------------------------------------------------
$listening = Get-NetTCPConnection -State Listen -LocalPort $Port -ErrorAction SilentlyContinue
if (-not $listening) {
  Remove-Item $log -ErrorAction SilentlyContinue
  $srv = Start-Process powershell.exe -ArgumentList @(
    '-NoProfile','-ExecutionPolicy','Bypass','-File',(Join-Path $here 'origin.ps1'),
    '-Port',$Port,'-Root',$root,'-Log',$log,'-ThrottleMs',$ThrottleMs
  ) -PassThru -WindowStyle Hidden
  for ($i = 0; $i -lt 60; $i++) {
    Start-Sleep -Milliseconds 250
    if (Get-NetTCPConnection -State Listen -LocalPort $Port -ErrorAction SilentlyContinue) { break }
  }
}
if (-not (Get-NetTCPConnection -State Listen -LocalPort $Port -ErrorAction SilentlyContinue)) {
  throw "origin failed to listen on $Port"
}
"origin: http://127.0.0.1:$Port  (log $log)"

$base = "http://127.0.0.1:$Port"
$results = @()

function Run-Rdm([object[]]$argv) {
  $sw = [Diagnostics.Stopwatch]::StartNew()
  $text = & $rdm @argv 2>&1 | Out-String
  $script:lastCode = $LASTEXITCODE
  $script:lastSecs = [math]::Round($sw.Elapsed.TotalSeconds, 2)
  return $text
}

function Check([string]$name, [bool]$ok, [string]$detail) {
  $script:results += [pscustomobject]@{ Name = $name; Ok = $ok; Detail = $detail }
  $tag = if ($ok) { 'PASS' } else { 'FAIL' }
  "[{0}] {1,-14} {2}" -f $tag, $name, $detail
}

function GoodFile([string]$path) {
  return (Test-Path $path) -and ((Get-FileHash $path -Algorithm SHA256).Hash -eq $ref)
}

# 1. clean Range server
$o = Join-Path $outDir 'normal.bin'; Remove-Item $o -ErrorAction SilentlyContinue
$t = Run-Rdm @("$base/normal/test.bin", '-o', $o, '-c', '4', '--no-resume', '--quiet')
Check 'normal' (($lastCode -eq 0) -and (GoodFile $o)) "exit=$lastCode ${lastSecs}s"

# 2. server ignores Range
$o = Join-Path $outDir 'norange.bin'; Remove-Item $o -ErrorAction SilentlyContinue
$t = Run-Rdm @("$base/norange/test.bin", '-o', $o, '-c', '4', '--no-resume', '--quiet')
Check 'norange' (($lastCode -eq 0) -and (GoodFile $o) -and ($t -match 'single connection')) "exit=$lastCode ${lastSecs}s"

# 3. redirect
$o = Join-Path $outDir 'redirect.bin'; Remove-Item $o -ErrorAction SilentlyContinue
$t = Run-Rdm @("$base/redirect/test.bin", '-o', $o, '-c', '4', '--no-resume', '--quiet')
Check 'redirect' (($lastCode -eq 0) -and (GoodFile $o)) "exit=$lastCode ${lastSecs}s"

# 4. cookie set on probe, resent on range requests
$o = Join-Path $outDir 'cookie.bin'; Remove-Item $o -ErrorAction SilentlyContinue
$t = Run-Rdm @("$base/cookie/test.bin", '-o', $o, '-c', '4', '--no-resume', '--quiet')
$cookieSeen = (Test-Path $log) -and ((Get-Content $log -Raw) -match 'scenario=cookie.*cookie=yes')
Check 'cookie' (($lastCode -eq 0) -and (GoodFile $o) -and $cookieSeen) "exit=$lastCode ${lastSecs}s cookie-on-range=$cookieSeen"

# 5. Basic auth
$o = Join-Path $outDir 'auth.bin'; Remove-Item $o -ErrorAction SilentlyContinue
$t = Run-Rdm @("http://user:pass@127.0.0.1:$Port/auth/test.bin", '-o', $o, '-c', '4', '--no-resume', '--quiet')
Check 'auth-ok' (($lastCode -eq 0) -and (GoodFile $o)) "exit=$lastCode ${lastSecs}s"

# 6. Basic auth missing -> must fail cleanly
$o = Join-Path $outDir 'authfail.bin'; Remove-Item $o -ErrorAction SilentlyContinue
$t = Run-Rdm @("$base/auth/test.bin", '-o', $o, '-c', '4', '--no-resume', '--quiet')
Check 'auth-fail' ($lastCode -ne 0) "exit=$lastCode ${lastSecs}s"

# 7. 429 + Retry-After
$o = Join-Path $outDir 'retry.bin'; Remove-Item $o -ErrorAction SilentlyContinue
$t = Run-Rdm @("$base/retry/test.bin", '-o', $o, '-c', '4', '--no-resume', '--quiet')
Check 'retry429' (($lastCode -eq 0) -and (GoodFile $o)) "exit=$lastCode ${lastSecs}s"

# 8. chunked / unknown length
$o = Join-Path $outDir 'chunked.bin'; Remove-Item $o -ErrorAction SilentlyContinue
$t = Run-Rdm @("$base/chunked/test.bin", '-o', $o, '-c', '4', '--no-resume', '--quiet')
Check 'chunked' (($lastCode -eq 0) -and (GoodFile $o)) "exit=$lastCode ${lastSecs}s"

# 9. UTF-8 Content-Disposition filename
$utfDir = Join-Path $outDir 'utf8'; Remove-Item $utfDir -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $utfDir | Out-Null
$t = Run-Rdm @("$base/utf8/test.bin", '-d', $utfDir, '-c', '4', '--no-resume', '--quiet')
$utfFile = Join-Path $utfDir ([char]0x0E17 + [char]0x0E14 + [char]0x0E2A + [char]0x0E2D + [char]0x0E1A + '.bin')  # ทดสอบ.bin
Check 'utf8-name' (($lastCode -eq 0) -and (GoodFile $utfFile)) "exit=$lastCode ${lastSecs}s name=$([IO.Path]::GetFileName($utfFile)) exists=$(Test-Path $utfFile)"

# 10. connection dropped mid-body -> retry recovers
$o = Join-Path $outDir 'drop.bin'; Remove-Item $o -ErrorAction SilentlyContinue
$t = Run-Rdm @("$base/drop/test.bin", '-o', $o, '-c', '4', '--no-resume', '--quiet', '--retries', '5')
Check 'drop-retry' (($lastCode -eq 0) -and (GoodFile $o)) "exit=$lastCode ${lastSecs}s"

# 11. stalled body -> read timeout, retry recovers
$o = Join-Path $outDir 'stall.bin'; Remove-Item $o -ErrorAction SilentlyContinue
$t = Run-Rdm @("$base/stall/test.bin", '-o', $o, '-c', '2', '--no-resume', '--quiet', '--timeout', '3', '--retries', '3')
Check 'stall-timeout' (($lastCode -eq 0) -and (GoodFile $o) -and ($lastSecs -lt 90)) "exit=$lastCode ${lastSecs}s"

# 12. Range stops being honored mid-download -> single-stream fallback
$o = Join-Path $outDir 'flaky.bin'; Remove-Item $o -ErrorAction SilentlyContinue
$t = Run-Rdm @("$base/flaky/test.bin", '-o', $o, '-c', '4', '--no-resume', '--quiet')
Check 'range-flaky' (($lastCode -eq 0) -and (GoodFile $o) -and ($t -match 'single stream')) "exit=$lastCode ${lastSecs}s"

# 13. 404 -> clean failure
$o = Join-Path $outDir 'notfound.bin'; Remove-Item $o -ErrorAction SilentlyContinue
$t = Run-Rdm @("$base/notfound", '-o', $o, '--quiet')
Check 'notfound' ($lastCode -ne 0) "exit=$lastCode ${lastSecs}s"

# 14. kill mid-download, resume, verify
$o = Join-Path $outDir 'resume.bin'; Remove-Item "$o*" -ErrorAction SilentlyContinue
$p = Start-Process -FilePath $rdm -ArgumentList @("$base/normal/test.bin", '-o', $o, '-c', '4') -PassThru -WindowStyle Hidden
Start-Sleep -Milliseconds 1200
if (-not $p.HasExited) { $p.Kill() }
Start-Sleep -Milliseconds 800
$side = "$o.rdm-state"
$hadSide = Test-Path $side
$t2 = Run-Rdm @("$base/normal/test.bin", '-o', $o, '-c', '4', '--quiet')
Check 'resume' (($lastCode -eq 0) -and (GoodFile $o)) "sidecar=$hadSide exit=$lastCode ${lastSecs}s"

""
$pass = ($results | Where-Object Ok).Count
$fail = $results.Count - $pass
"==== $pass passed, $fail failed / $($results.Count) ===="
if ($fail -gt 0) { $results | Where-Object { -not $_.Ok } | ForEach-Object { "FAILED: $($_.Name) -> $($_.Detail)" } }

if (-not $KeepServer -and $srv) { try { Stop-Process -Id $srv.Id -Force } catch {} }
