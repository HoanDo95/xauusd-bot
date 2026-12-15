[CmdletBinding()]
param(
    [switch]$Build,
    [switch]$WithExnessSync,
    [string]$ExnessSourcePath = "",
    [int]$ApiPort = 8090,
    [int]$WebPort = 3000,
    [switch]$NoWeb
)

$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$DataDir = Join-Path $RepoRoot "data"
$LogDir = Join-Path $DataDir "logs"
$ApiBin = Join-Path $RepoRoot "rust-backend\target\release\gold-signal-bot.exe"
$NextBin = Join-Path $RepoRoot "node_modules\next\dist\bin\next"
$NextBuildId = Join-Path $RepoRoot ".next\BUILD_ID"
$EnvCandidates = @(
    (Join-Path $RepoRoot "rust-backend\.env"),
    (Join-Path $RepoRoot ".env")
)

New-Item -ItemType Directory -Force -Path $LogDir | Out-Null

function Get-RunningProcessFromPidFile {
    param([string]$PidFile)
    if (-not (Test-Path $PidFile)) {
        return $null
    }
    $raw = (Get-Content -Raw -Path $PidFile -ErrorAction SilentlyContinue)
    if ([string]::IsNullOrWhiteSpace($raw)) {
        return $null
    }
    $pidValue = 0
    if (-not [int]::TryParse($raw.Trim(), [ref]$pidValue)) {
        return $null
    }
    return Get-Process -Id $pidValue -ErrorAction SilentlyContinue
}

function Import-DotEnvFile {
    param([string]$Path)
    $loaded = @{}
    foreach ($line in Get-Content -Path $Path -Encoding UTF8) {
        $trimmed = $line.Trim()
        if ($trimmed.Length -eq 0 -or $trimmed.StartsWith("#")) {
            continue
        }
        $idx = $trimmed.IndexOf("=")
        if ($idx -lt 1) {
            continue
        }
        $key = $trimmed.Substring(0, $idx).Trim()
        $val = $trimmed.Substring($idx + 1).Trim()
        if (($val.StartsWith('"') -and $val.EndsWith('"')) -or ($val.StartsWith("'") -and $val.EndsWith("'"))) {
            if ($val.Length -ge 2) {
                $val = $val.Substring(1, $val.Length - 2)
            }
        }
        $loaded[$key] = $val
    }
    return $loaded
}

function Invoke-HealthProbe {
    param([string]$Url)
    try {
        $resp = Invoke-WebRequest -Uri $Url -UseBasicParsing -TimeoutSec 5
        return @{
            Reachable  = $true
            StatusCode = [int]$resp.StatusCode
            Body       = $resp.Content
        }
    } catch {
        $webResp = $_.Exception.Response
        if ($null -ne $webResp) {
            $statusCode = [int]$webResp.StatusCode
            $body = ""
            try {
                $reader = New-Object System.IO.StreamReader($webResp.GetResponseStream())
                $body = $reader.ReadToEnd()
                $reader.Close()
            } catch {}
            return @{
                Reachable  = $true
                StatusCode = $statusCode
                Body       = $body
            }
        }
        return @{
            Reachable  = $false
            StatusCode = 0
            Body       = ""
        }
    }
}

if ($Build) {
    Write-Host "[build] Building Rust release binaries..." -ForegroundColor Cyan
    Push-Location (Join-Path $RepoRoot "rust-backend")
    try {
        cargo build --release --locked --bin gold-signal-bot --bin trigger_report --bin news_report --bin funnel_report
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }

    if (-not $NoWeb) {
        Write-Host "[build] Building Next.js dashboard..." -ForegroundColor Cyan
        Push-Location $RepoRoot
        try {
            if (-not (Test-Path (Join-Path $RepoRoot "node_modules"))) {
                npm.cmd ci --no-audit --no-fund
                if ($LASTEXITCODE -ne 0) {
                    throw "npm ci failed with exit code $LASTEXITCODE"
                }
            }
            if (Test-Path (Join-Path $RepoRoot ".next")) {
                Remove-Item -Recurse -Force (Join-Path $RepoRoot ".next")
            }
            npx.cmd next build
            if ($LASTEXITCODE -ne 0) {
                throw "next build failed with exit code $LASTEXITCODE"
            }
        } finally {
            Pop-Location
        }
    }
}

if (-not (Test-Path $ApiBin)) {
    throw "Missing Rust binary: $ApiBin. Run with -Build first."
}
if (-not $NoWeb -and (-not (Test-Path $NextBin) -or -not (Test-Path $NextBuildId))) {
    throw "Missing Next.js build (.next/BUILD_ID or node_modules). Run with -Build first."
}

$envFile = $EnvCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
$dotEnv = @{}
if ($envFile) {
    Write-Host "[env] Loading $envFile" -ForegroundColor Gray
    $dotEnv = Import-DotEnvFile -Path $envFile
} else {
    Write-Warning "No rust-backend\.env or .env found. Starting with current environment defaults."
}

$stateFile = Join-Path $DataDir "bot_state.json"
if (-not (Test-Path $stateFile)) {
    Write-Warning "No data\bot_state.json found yet. Bot will start with clean default profile."
}

# Start Exness MT5 sync if requested or if MT5 xauusd_bars.json is already present.
$syncPidFile = Join-Path $DataDir "exness-sync.pid"
$detectedMt5 = $null
if (-not [string]::IsNullOrWhiteSpace($ExnessSourcePath)) {
    $detectedMt5 = $ExnessSourcePath
} else {
    $mt5Candidate = Get-ChildItem -Path "$env:APPDATA\MetaQuotes\Terminal\*\MQL5\Files\xauusd_bars.json" -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTimeUtc -Descending |
        Select-Object -First 1
    if ($null -ne $mt5Candidate) {
        $detectedMt5 = $mt5Candidate.FullName
    }
}

if ($WithExnessSync -or ($null -ne $detectedMt5)) {
    $runningSync = Get-RunningProcessFromPidFile -PidFile $syncPidFile
    if ($null -ne $runningSync) {
        Write-Host "[exness-sync] Already running (PID $($runningSync.Id))" -ForegroundColor Yellow
    } else {
        $syncScript = Join-Path $PSScriptRoot "sync-exness-bars.ps1"
        $syncArgs = @("-NoProfile", "-File", $syncScript)
        if (-not [string]::IsNullOrWhiteSpace($ExnessSourcePath)) {
            $syncArgs += @("-SourcePath", $ExnessSourcePath)
        }
        $syncProc = Start-Process -FilePath "powershell.exe" `
            -ArgumentList $syncArgs `
            -WorkingDirectory $RepoRoot `
            -WindowStyle Hidden `
            -RedirectStandardOutput (Join-Path $LogDir "exness-sync.out.log") `
            -RedirectStandardError (Join-Path $LogDir "exness-sync.err.log") `
            -PassThru
        Set-Content -Path $syncPidFile -Value $syncProc.Id -Encoding ASCII
        Write-Host "[exness-sync] Started (PID $($syncProc.Id))" -ForegroundColor Green
    }
}

# Start Rust API backend (PORT forced to $ApiPort so legacy PORT=3000 in .env cannot collide).
$apiPidFile = Join-Path $DataDir "api.pid"
$runningApi = Get-RunningProcessFromPidFile -PidFile $apiPidFile
if ($null -ne $runningApi) {
    Write-Host "[api] Already running (PID $($runningApi.Id))" -ForegroundColor Yellow
} else {
    $savedEnv = @{}
    foreach ($entry in $dotEnv.GetEnumerator()) {
        $k = $entry.Key
        $savedEnv[$k] = [System.Environment]::GetEnvironmentVariable($k, "Process")
        [System.Environment]::SetEnvironmentVariable($k, $entry.Value, "Process")
    }
    $savedPort = [System.Environment]::GetEnvironmentVariable("PORT", "Process")
    $savedRustLog = [System.Environment]::GetEnvironmentVariable("RUST_LOG", "Process")
    $savedTz = [System.Environment]::GetEnvironmentVariable("TZ", "Process")

    try {
        [System.Environment]::SetEnvironmentVariable("PORT", "$ApiPort", "Process")
        if ([string]::IsNullOrWhiteSpace([System.Environment]::GetEnvironmentVariable("RUST_LOG", "Process"))) {
            [System.Environment]::SetEnvironmentVariable("RUST_LOG", "info", "Process")
        }
        [System.Environment]::SetEnvironmentVariable("TZ", "Asia/Ho_Chi_Minh", "Process")

        $apiProc = Start-Process -FilePath $ApiBin `
            -WorkingDirectory $RepoRoot `
            -WindowStyle Hidden `
            -RedirectStandardOutput (Join-Path $LogDir "api.out.log") `
            -RedirectStandardError (Join-Path $LogDir "api.err.log") `
            -PassThru
        Set-Content -Path $apiPidFile -Value $apiProc.Id -Encoding ASCII
        Write-Host "[api] Started gold-signal-bot.exe on 127.0.0.1:$ApiPort (PID $($apiProc.Id))" -ForegroundColor Green
    } finally {
        foreach ($entry in $savedEnv.GetEnumerator()) {
            [System.Environment]::SetEnvironmentVariable($entry.Key, $entry.Value, "Process")
        }
        [System.Environment]::SetEnvironmentVariable("PORT", $savedPort, "Process")
        [System.Environment]::SetEnvironmentVariable("RUST_LOG", $savedRustLog, "Process")
        [System.Environment]::SetEnvironmentVariable("TZ", $savedTz, "Process")
    }
}

# Start Next.js dashboard (proxies /api/* and /health to 127.0.0.1:$ApiPort).
if (-not $NoWeb) {
    $webPidFile = Join-Path $DataDir "web.pid"
    $runningWeb = Get-RunningProcessFromPidFile -PidFile $webPidFile
    if ($null -ne $runningWeb) {
        Write-Host "[web] Already running (PID $($runningWeb.Id))" -ForegroundColor Yellow
    } else {
        $savedWebPort = [System.Environment]::GetEnvironmentVariable("PORT", "Process")
        $savedBackendUrl = [System.Environment]::GetEnvironmentVariable("RUST_BACKEND_URL", "Process")
        try {
            [System.Environment]::SetEnvironmentVariable("PORT", "$WebPort", "Process")
            [System.Environment]::SetEnvironmentVariable("RUST_BACKEND_URL", "http://127.0.0.1:$ApiPort", "Process")

            $webProc = Start-Process -FilePath "node.exe" `
                -ArgumentList @($NextBin, "start", "-H", "127.0.0.1", "-p", "$WebPort") `
                -WorkingDirectory $RepoRoot `
                -WindowStyle Hidden `
                -RedirectStandardOutput (Join-Path $LogDir "web.out.log") `
                -RedirectStandardError (Join-Path $LogDir "web.err.log") `
                -PassThru
            Set-Content -Path $webPidFile -Value $webProc.Id -Encoding ASCII
            Write-Host "[web] Started Next.js dashboard on http://127.0.0.1:$WebPort (PID $($webProc.Id))" -ForegroundColor Green
        } finally {
            [System.Environment]::SetEnvironmentVariable("PORT", $savedWebPort, "Process")
            [System.Environment]::SetEnvironmentVariable("RUST_BACKEND_URL", $savedBackendUrl, "Process")
        }
    }
}

# Wait up to 30s for API health response (200 healthy or 503 degraded).
$healthUrl = "http://127.0.0.1:$ApiPort/api/health"
$probe = $null
for ($i = 1; $i -le 15; $i++) {
    $probe = Invoke-HealthProbe -Url $healthUrl
    if ($probe.Reachable) {
        break
    }
    Start-Sleep -Seconds 2
}

if ($probe -and $probe.Reachable) {
    $health = $null
    try { $health = $probe.Body | ConvertFrom-Json } catch {}
    if ($null -ne $health) {
        $color = if ($probe.StatusCode -eq 200) { "Green" } else { "Yellow" }
        Write-Host ("[health] HTTP {0} | status={1} | feedOk={2} | dataSource={3} | volumeSource={4} | candleAgeSecs={5} | warnings={6}" -f `
            $probe.StatusCode, $health.status, $health.feedOk, $health.dataSource, $health.volumeSource, $health.candleAgeSecs, ($health.configWarnings | Measure-Object).Count) -ForegroundColor $color
    } else {
        Write-Host "[health] HTTP $($probe.StatusCode) (non-JSON body)" -ForegroundColor Yellow
    }
} else {
    Write-Warning "API did not answer on $healthUrl within 30s. Check $LogDir\api.err.log"
}

if (-not $NoWeb) {
    Write-Host "[ready] Dashboard: http://127.0.0.1:$WebPort | API Health: $healthUrl" -ForegroundColor Cyan
}
