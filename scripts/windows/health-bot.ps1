param(
  [string]$Url = "http://127.0.0.1:8090/api/health",
  [int]$TimeoutSec = 5
)

$raw = & curl.exe -sS -m $TimeoutSec -w "`n%{http_code}" $Url 2>$null
if ($LASTEXITCODE -ne 0 -or -not $raw) {
  Write-Error "API did not respond at $Url"
  exit 2
}

$text = ($raw -join "`n")
$idx = $text.LastIndexOf("`n")
if ($idx -lt 0) {
  Write-Error "Unexpected response from $Url"
  exit 2
}

$code = 0
if (-not [int]::TryParse($text.Substring($idx + 1).Trim(), [ref]$code)) {
  Write-Error "Unexpected HTTP status from $Url"
  exit 2
}

$b = $null
try { $b = $text.Substring(0, $idx) | ConvertFrom-Json } catch {}
if ($null -eq $b) {
  Write-Error "API returned non-JSON body (HTTP $code)"
  exit 2
}

$b | Select-Object status, configGuardOk, strategyVersion, configHash, feedOk,
  dataSource, livePrice, candleAgeSecs, lastScanAgeSecs, signalsToday,
  signalsCount, killSwitchActive | Format-List

if ($code -ne 200 -or $b.status -ne "healthy") {
  Write-Warning "API degraded (HTTP $code). Check feed/MT5/scanner."
  exit 1
}
if ($null -ne $b.candleAgeSecs -and $b.candleAgeSecs -gt 900) {
  Write-Warning "Candle stale > 15 minutes: $($b.candleAgeSecs)s"
}
if ($null -ne $b.lastScanAgeSecs -and $b.lastScanAgeSecs -gt 60) {
  Write-Warning "Scanner has not scanned for > 60s: $($b.lastScanAgeSecs)s"
}
exit 0
