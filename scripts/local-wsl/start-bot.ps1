$ErrorActionPreference = "Stop"

$root = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
Set-Location $root

$mt5 = "C:\Program Files\MetaTrader 5 EXNESS\terminal64.exe"
$feed = "C:\mt5-jason\MQL5\Files\xauusd_bars.json"
$exporter = Join-Path $root "scripts\local-mt5\exness_exporter.py"
$logs = Join-Path $root "logs"
New-Item -ItemType Directory -Force -Path $logs | Out-Null

function Get-ProcByCommandLine {
  param([string]$Name, [string]$Pattern)
  Get-CimInstance Win32_Process -Filter "Name='$Name'" -ErrorAction SilentlyContinue | Where-Object {
    $_.CommandLine -and ($_.CommandLine -match $Pattern)
  }
}

function Start-DetachedProcess {
  param([string]$CommandLine, [string]$WorkingDirectory = "")
  $createArgs = @{ CommandLine = $CommandLine }
  if ($WorkingDirectory) { $createArgs.CurrentDirectory = $WorkingDirectory }
  # Win32_Process.Create spawns outside this PowerShell process tree so callers
  # capturing stdout/stderr (or job objects) are not kept open by MT5/Python.
  $r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments $createArgs -ErrorAction Stop
  if ($r.ReturnValue -ne 0) { throw "Win32_Process.Create failed (rc=$($r.ReturnValue)): $CommandLine" }
  return $r.ProcessId
}

# 1) Make sure ONLY the MT5 Python exporter writes the feed file.
#    Stop the legacy Node Exness API exporter and the Rust API exporter inside WSL.
Get-ProcByCommandLine -Name "node.exe" -Pattern "exness_api_exporter\.mjs" | ForEach-Object {
  try { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue; Write-Host "Stopped legacy Node API exporter (pid $($_.ProcessId))." } catch {}
}
$prevEap = $ErrorActionPreference
$ErrorActionPreference = "SilentlyContinue"
try {
  wsl -d xauusd -u root -e /opt/xauusd/stop-exporter.sh 2>$null | Out-Null
} catch {}
$ErrorActionPreference = $prevEap

# 2) Start native Exness MT5 terminal if needed and wait for its saved login
#    (title looks like "213949366 - Exness-MT5Real28 - Hedge - ...").
$mt5Proc = Get-Process terminal64 -ErrorAction SilentlyContinue | Where-Object {
  $_.Path -and ($_.Path -ieq $mt5)
}
if (-not $mt5Proc) {
  if (Test-Path -LiteralPath $mt5) {
    $mt5Pid = Start-DetachedProcess -CommandLine "`"$mt5`"" -WorkingDirectory (Split-Path -Parent $mt5)
    Write-Host "Started MT5: $mt5 (pid $mt5Pid)"
  } else {
    throw "MT5 executable not found: $mt5"
  }
}
$loggedIn = $false
for ($i = 0; $i -lt 45; $i++) {
  $p = Get-Process terminal64 -ErrorAction SilentlyContinue | Where-Object {
    $_.Path -and ($_.Path -ieq $mt5)
  } | Select-Object -First 1
  if ($p -and $p.MainWindowTitle -and ($p.MainWindowTitle -match '^\d{5,}\s*-')) {
    $loggedIn = $true
    Write-Host "MT5 logged in: $($p.MainWindowTitle)"
    break
  }
  Start-Sleep -Seconds 1
}
if (-not $loggedIn) {
  Write-Warning "MT5 chua xac nhan dang nhap trong 45s (co the van dang ket noi). Se thu khoi dong Python exporter."
}

# 3) Start/restart the read-only MetaTrader5 Python exporter (no EA attach needed).
function Test-FeedFresh {
  if (Test-Path -LiteralPath $feed) {
    $age = ((Get-Date) - (Get-Item -LiteralPath $feed).LastWriteTime).TotalSeconds
    return ($age -lt 90)
  }
  return $false
}
function Wait-FeedFresh {
  param([int]$Seconds)
  $loops = [int][Math]::Ceiling($Seconds / 2)
  for ($i = 0; $i -lt $loops; $i++) {
    if (Test-FeedFresh) { return $true }
    Start-Sleep -Seconds 2
  }
  return $false
}
function Start-Mt5PythonExporter {
  $py = (Get-Command python.exe -ErrorAction SilentlyContinue).Source
  if (-not $py) { throw "python.exe not found in PATH." }
  if (-not (Test-Path -LiteralPath $exporter)) { throw "MT5 exporter script not found: $exporter" }
  $outLog = Join-Path $logs "exness_exporter.out.log"
  $errLog = Join-Path $logs "exness_exporter.err.log"
  $cmd = 'cmd.exe /c ""' + $py + '" "' + $exporter + '" >> "' + $outLog + '" 2>> "' + $errLog + '""'
  $null = Start-DetachedProcess -CommandLine $cmd -WorkingDirectory $root
  Write-Host "Started MT5 exporter: $exporter"
}

$exporterProc = Get-ProcByCommandLine -Name "python.exe" -Pattern "exness_exporter\.py"
if ($exporterProc -and -not (Test-FeedFresh)) {
  $exporterProc | ForEach-Object {
    try { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue; Write-Host "Stopped stale MT5 exporter (pid $($_.ProcessId))." } catch {}
  }
  $exporterProc = $null
}
if (-not $exporterProc) {
  Start-Mt5PythonExporter
} else {
  Write-Host "MT5 exporter already running (pid $($exporterProc[0].ProcessId))."
}

$fresh = Wait-FeedFresh -Seconds 60
if (-not $fresh) {
  Write-Warning "Feed chua tuoi sau 60s; restart MT5 Python exporter mot lan..."
  Get-ProcByCommandLine -Name "python.exe" -Pattern "exness_exporter\.py" | ForEach-Object {
    try { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue } catch {}
  }
  Start-Sleep -Seconds 1
  Start-Mt5PythonExporter
  $fresh = Wait-FeedFresh -Seconds 45
}
if (-not $fresh) {
  Write-Warning "Exness bars file is missing/stale (>90s). Check MT5 login + logs\exness_exporter.*.log."
}

# 4) Start the API binary directly inside the lightweight WSL distro.
# Compare the WSL clock against the real Windows UTC clock (not the Windows
# local timezone). After a WSL restart the VM clock is usually already correct,
# so only use libfaketime when the two clocks actually differ.
$wslClockLine = $null
$wslClockRaw = ""
for ($i = 0; $i -lt 6; $i++) {
  $prevEapClock = $ErrorActionPreference
  $ErrorActionPreference = "SilentlyContinue"
  try {
    $wslClockRaw = (& wsl.exe -d xauusd -u root -e date +%s 2>$null | Out-String).Trim()
  } finally {
    $ErrorActionPreference = $prevEapClock
  }
  $wslClockLine = ($wslClockRaw -split "`r?`n" | Where-Object { $_ -match '^\d+$' } | Select-Object -Last 1)
  if ($wslClockLine) { break }
  # A cold WSL VM (especially with the 512MB cap) can time out on the first
  # wsl.exe handshake; retry until the distro is responsive.
  Start-Sleep -Seconds 2
}
$wslEpoch = 0L
if (-not $wslClockLine -or -not [long]::TryParse($wslClockLine.Trim(), [ref]$wslEpoch)) {
  throw "Could not read the WSL clock (got: $wslClockRaw)."
}
$offsetSeconds = [long][DateTimeOffset]::UtcNow.ToUnixTimeSeconds() - $wslEpoch
if ([Math]::Abs($offsetSeconds) -lt 5) {
  $fakeTime = ""
  Write-Host "WSL clock matches Windows UTC (offset ${offsetSeconds}s); not using libfaketime."
} else {
  if ($offsetSeconds -gt 0) { $fakeTime = "+${offsetSeconds}s" } else { $fakeTime = "${offsetSeconds}s" }
  Write-Host "WSL clock differs from Windows UTC by ${offsetSeconds}s; applying libfaketime FAKETIME=$fakeTime."
}
$wslExit = 1
for ($i = 0; $i -lt 4; $i++) {
  $prevEapWsl = $ErrorActionPreference
  $ErrorActionPreference = "SilentlyContinue"
  try {
    wsl -d xauusd -u root -e env "XAUUSD_FAKETIME=$fakeTime" /opt/xauusd/start-api.sh 2>$null
    $wslExit = $LASTEXITCODE
  } finally {
    $ErrorActionPreference = $prevEapWsl
  }
  if ($wslExit -eq 0) { break }
  Start-Sleep -Seconds 2
}
if ($wslExit -ne 0) { throw "Failed to start API inside WSL distro xauusd." }

function Get-BotHealth {
  param(
    [string]$HealthUrl = "http://127.0.0.1:8090/api/health",
    [int]$Timeout = 5
  )
  $prevEap = $ErrorActionPreference
  $ErrorActionPreference = "SilentlyContinue"
  $raw = & curl.exe -sS -m $Timeout -w "`n%{http_code}" $HealthUrl 2>$null
  $curlExit = $LASTEXITCODE
  $ErrorActionPreference = $prevEap
  if ($curlExit -ne 0 -or -not $raw) { return $null }
  $text = ($raw -join "`n")
  $idx = $text.LastIndexOf("`n")
  if ($idx -lt 0) { return $null }
  $code = 0
  if (-not [int]::TryParse($text.Substring($idx + 1).Trim(), [ref]$code)) { return $null }
  $body = $null
  try { $body = $text.Substring(0, $idx) | ConvertFrom-Json } catch {}
  return [pscustomobject]@{ StatusCode = $code; Body = $body }
}

# 5) Wait for API response (WSL2 localhost forwarding exposes 127.0.0.1:8090).
$last = $null
$healthy = $false
for ($i = 0; $i -lt 30; $i++) {
  $h = Get-BotHealth
  if ($null -ne $h -and $null -ne $h.Body) {
    $last = $h
    if ($h.StatusCode -eq 200 -and $h.Body.status -eq "healthy") {
      $healthy = $true
      break
    }
  }
  Start-Sleep -Seconds 2
}

if ($null -eq $last) {
  throw "API did not respond at http://127.0.0.1:8090/api/health. Check: wsl -d xauusd -u root -e tail -50 /opt/xauusd/logs/api.log"
}

$b = $last.Body
$b | Select-Object status, configGuardOk, feedOk, dataSource, livePrice,
  candleAgeSecs, lastScanAgeSecs, signalsCount | Format-List

if (-not $healthy) {
  Write-Warning "API responded but is degraded (HTTP $($last.StatusCode)). Check MT5 login + Python exporter feed."
  exit 0
}
exit 0
