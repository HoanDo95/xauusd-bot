[CmdletBinding()]
param()

$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$DataDir = Join-Path $RepoRoot "data"

function Stop-FromPidFile {
    param(
        [string]$Label,
        [string]$PidFile
    )
    if (-not (Test-Path $PidFile)) {
        Write-Host "[$Label] Not running (no pid file)." -ForegroundColor Gray
        return
    }
    $raw = (Get-Content -Raw -Path $PidFile -ErrorAction SilentlyContinue)
    $pidValue = 0
    if (-not [string]::IsNullOrWhiteSpace($raw) -and [int]::TryParse($raw.Trim(), [ref]$pidValue)) {
        $proc = Get-Process -Id $pidValue -ErrorAction SilentlyContinue
        if ($null -ne $proc) {
            Stop-Process -Id $pidValue -Force -ErrorAction SilentlyContinue
            Write-Host "[$Label] Stopped PID $pidValue ($($proc.ProcessName))." -ForegroundColor Green
        } else {
            Write-Host "[$Label] Stale PID $pidValue already exited." -ForegroundColor Yellow
        }
    }
    Remove-Item -Force -Path $PidFile -ErrorAction SilentlyContinue
}

Stop-FromPidFile -Label "web" -PidFile (Join-Path $DataDir "web.pid")
Stop-FromPidFile -Label "api" -PidFile (Join-Path $DataDir "api.pid")
Stop-FromPidFile -Label "mt5-exporter" -PidFile (Join-Path $DataDir "mt5-exporter.pid")
