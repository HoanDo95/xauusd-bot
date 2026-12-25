[CmdletBinding()]
param(
    [int]$ApiPort = 8090,
    [int]$WebPort = 3000,
    [switch]$NoWeb
)

$ErrorActionPreference = "Continue"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$DataDir = Join-Path $RepoRoot "data"

function Show-PidStatus {
    param(
        [string]$Label,
        [string]$PidFile
    )
    if (-not (Test-Path $PidFile)) {
        Write-Host ("[{0}] STOPPED" -f $Label) -ForegroundColor Gray
        return
    }
    $raw = (Get-Content -Raw -Path $PidFile -ErrorAction SilentlyContinue)
    $pidValue = 0
    if (-not [string]::IsNullOrWhiteSpace($raw) -and [int]::TryParse($raw.Trim(), [ref]$pidValue)) {
        $proc = Get-Process -Id $pidValue -ErrorAction SilentlyContinue
        if ($null -ne $proc) {
            $memMb = [math]::Round($proc.WorkingSet64 / 1MB, 1)
            Write-Host ("[{0}] RUNNING (PID {1}, {2} MB)" -f $Label, $pidValue, $memMb) -ForegroundColor Green
            return
        }
    }
    Write-Host ("[{0}] DEAD (stale pid file: {1})" -f $Label, $PidFile) -ForegroundColor Red
}

Show-PidStatus -Label "api" -PidFile (Join-Path $DataDir "api.pid")
if (-not $NoWeb) {
    Show-PidStatus -Label "web" -PidFile (Join-Path $DataDir "web.pid")
}
Show-PidStatus -Label "mt5-exporter" -PidFile (Join-Path $DataDir "mt5-exporter.pid")
$barsFile = Join-Path $DataDir "exness_bars.json"
if (Test-Path $barsFile) {
    $ageSecs = [int]((Get-Date) - (Get-Item $barsFile).LastWriteTime).TotalSeconds
    $ageColor = if ($ageSecs -le 180) { "Green" } else { "Red" }
    Write-Host ("[mt5-exporter] data\exness_bars.json updated {0}s ago" -f $ageSecs) -ForegroundColor $ageColor
}

$healthUrl = "http://127.0.0.1:$ApiPort/api/health"
$statusCode = 0
$body = ""
try {
    $resp = Invoke-WebRequest -Uri $healthUrl -UseBasicParsing -TimeoutSec 5
    $statusCode = [int]$resp.StatusCode
    $body = $resp.Content
} catch {
    $webResp = $_.Exception.Response
    if ($null -ne $webResp) {
        $statusCode = [int]$webResp.StatusCode
        try {
            $reader = New-Object System.IO.StreamReader($webResp.GetResponseStream())
            $body = $reader.ReadToEnd()
            $reader.Close()
        } catch {}
    }
}

if ($statusCode -gt 0 -and -not [string]::IsNullOrWhiteSpace($body)) {
    try {
        $h = $body | ConvertFrom-Json
        $color = if ($statusCode -eq 200) { "Green" } else { "Yellow" }
        Write-Host ""
        Write-Host ("API Health (HTTP {0}): status={1} | feedOk={2} | isActive={3} | marketOpen={4}" -f `
            $statusCode, $h.status, $h.feedOk, $h.isActive, $h.marketOpen) -ForegroundColor $color
        Write-Host ("Feed: dataSource={0} | volumeSource={1} | candleAgeSecs={2} | livePrice={3} | spreadUsd={4}" -f `
            $h.dataSource, $h.volumeSource, $h.candleAgeSecs, $h.livePrice, $h.spreadUsd)
        Write-Host ("Signals: total={0} | today={1} | configGuardOk={2} | warnings={3}" -f `
            $h.signalsCount, $h.signalsToday, $h.configGuardOk, ($h.configWarnings | Measure-Object).Count)
    } catch {
        Write-Host "API Health HTTP $statusCode (unparseable JSON)" -ForegroundColor Yellow
    }
} else {
    Write-Host "API Health: UNREACHABLE at $healthUrl" -ForegroundColor Red
}

if ($NoWeb) { return }
if (-not (Get-Command node.exe -ErrorAction SilentlyContinue)) {
    throw "Dashboard requires Node.js 24. Install Node.js 24 (https://nodejs.org/download/release/latest-v24.x/), reopen PowerShell, or use -NoWeb for API only."
}
try {
    $webResp = Invoke-WebRequest -Uri "http://127.0.0.1:$WebPort" -UseBasicParsing -TimeoutSec 5
    Write-Host ("Web UI: HTTP {0} at http://127.0.0.1:{1}" -f [int]$webResp.StatusCode, $WebPort) -ForegroundColor Green
} catch {
    Write-Host ("Web UI: UNREACHABLE at http://127.0.0.1:{0}" -f $WebPort) -ForegroundColor Red
}
