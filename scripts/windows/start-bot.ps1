[CmdletBinding()]
param(
    [switch]$Build,
    [switch]$NoMt5,
    [string]$Mt5TerminalPath = "",
    [string]$Mt5Symbol = "",
    [int]$ApiPort = 8090,
    [int]$WebPort = 3000,
    [switch]$NoWeb
)

$ErrorActionPreference = "Stop"

if (-not $NoWeb -and (-not (Get-Command node.exe -ErrorAction SilentlyContinue) -or
    ($Build -and (-not (Get-Command npm.cmd -ErrorAction SilentlyContinue) -or
                  -not (Get-Command npx.cmd -ErrorAction SilentlyContinue))))) {
    throw "Dashboard requires Node.js 24 with npm. Install Node.js 24 (https://nodejs.org/download/release/latest-v24.x/), reopen PowerShell, or use -NoWeb for API only."
}

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$DataDir = Join-Path $RepoRoot "data"
$LogDir = Join-Path $DataDir "logs"
$ApiBin = Join-Path $RepoRoot "rust-backend\target\release\gold-signal-bot.exe"
$NextBin = Join-Path $RepoRoot "node_modules\next\dist\bin\next"
$NextBuildId = Join-Path $RepoRoot ".next\BUILD_ID"
$Mt5Python = Join-Path $RepoRoot ".venv-mt5\Scripts\python.exe"
$Mt5Exporter = Join-Path $RepoRoot "mt5\mt5_bars_exporter.py"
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

    if (-not $NoMt5 -and -not (Test-Path $Mt5Python)) {
        Write-Host "[build] Creating MT5 exporter venv (.venv-mt5)..." -ForegroundColor Cyan
        python -m venv (Join-Path $RepoRoot ".venv-mt5")
        if ($LASTEXITCODE -ne 0) {
            throw "python -m venv failed with exit code $LASTEXITCODE"
        }
        & $Mt5Python -m pip install --disable-pip-version-check -q -r (Join-Path $RepoRoot "mt5\requirements.txt")
        if ($LASTEXITCODE -ne 0) {
            throw "pip install MetaTrader5 failed with exit code $LASTEXITCODE"
        }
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

# Start the read-only MT5 exporter (Python MetaTrader5 package -> data\exness_bars.json).
# Terminal: -Mt5TerminalPath, else MT5_TERMINAL_PATH in .env, else the running terminal64.exe.
if (-not $NoMt5) {
    $mt5PidFile = Join-Path $DataDir "mt5-exporter.pid"
    $runningExporter = Get-RunningProcessFromPidFile -PidFile $mt5PidFile
    if ($null -ne $runningExporter) {
        Write-Host "[mt5-exporter] Already running (PID $($runningExporter.Id))" -ForegroundColor Yellow
    } elseif (-not (Test-Path $Mt5Python)) {
        Write-Warning "[mt5-exporter] Missing .venv-mt5. Run with -Build once (needs Python). Bot will use its fallback data source."
    } else {
        $terminalPath = $Mt5TerminalPath
        if ([string]::IsNullOrWhiteSpace($terminalPath)) { $terminalPath = $dotEnv["MT5_TERMINAL_PATH"] }
        if ([string]::IsNullOrWhiteSpace($terminalPath)) {
            $terminalProc = Get-Process terminal64 -ErrorAction SilentlyContinue |
                Where-Object { $_.Path } | Select-Object -First 1
            if ($null -ne $terminalProc) { $terminalPath = $terminalProc.Path }
        }
        if ([string]::IsNullOrWhiteSpace($terminalPath)) {
            Write-Warning "[mt5-exporter] No running MT5 terminal found and MT5_TERMINAL_PATH is not set. Open MT5 first. Bot will use its fallback data source."
        } else {
            $symbol = $Mt5Symbol
            if ([string]::IsNullOrWhiteSpace($symbol)) { $symbol = $dotEnv["MT5_SYMBOL"] }
            $exporterArgs = @("-I", "`"$Mt5Exporter`"", "--terminal-path", "`"$terminalPath`"")
            if (-not [string]::IsNullOrWhiteSpace($symbol)) { $exporterArgs += @("--symbol", $symbol) }
            if (-not [string]::IsNullOrWhiteSpace($dotEnv["MT5_SERVER_UTC_OFFSET"])) {
                $exporterArgs += @("--server-utc-offset", $dotEnv["MT5_SERVER_UTC_OFFSET"])
            }
            $exporterProc = Start-Process -FilePath $Mt5Python `
                -ArgumentList $exporterArgs `
                -WorkingDirectory $RepoRoot `
                -WindowStyle Hidden `
                -RedirectStandardOutput (Join-Path $LogDir "mt5-exporter.out.log") `
                -RedirectStandardError (Join-Path $LogDir "mt5-exporter.err.log") `
                -PassThru
            Set-Content -Path $mt5PidFile -Value $exporterProc.Id -Encoding ASCII
            Write-Host "[mt5-exporter] Started (PID $($exporterProc.Id)) attached to $terminalPath" -ForegroundColor Green

            # Give the exporter a moment to write its first snapshot so the API starts on MT5 data.
            $barsFile = Join-Path $DataDir "exness_bars.json"
            $startedAt = Get-Date
            for ($i = 0; $i -lt 30; $i++) {
                if ((Test-Path $barsFile) -and (Get-Item $barsFile).LastWriteTime -ge $startedAt.AddSeconds(-1)) { break }
                if ($exporterProc.HasExited) { break }
                Start-Sleep -Milliseconds 500
            }
            if ((Test-Path $barsFile) -and (Get-Item $barsFile).LastWriteTime -ge $startedAt.AddSeconds(-1)) {
                Write-Host "[mt5-exporter] First snapshot written to $barsFile" -ForegroundColor Green
            } else {
                Write-Warning "[mt5-exporter] No snapshot yet. Check $LogDir\mt5-exporter.out.log"
            }
        }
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
