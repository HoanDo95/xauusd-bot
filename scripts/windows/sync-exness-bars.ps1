[CmdletBinding()]
param(
    [string]$SourcePath = "",
    [string]$DestPath = "",
    [int]$IntervalSeconds = 15,
    [switch]$Once
)

$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
if ([string]::IsNullOrWhiteSpace($DestPath)) {
    $DestPath = Join-Path $RepoRoot "data\exness_bars.json"
}

$destDir = Split-Path -Parent $DestPath
if (-not [string]::IsNullOrWhiteSpace($destDir)) {
    New-Item -ItemType Directory -Force -Path $destDir | Out-Null
}

function Resolve-Mt5BarsFile {
    param([string]$ExplicitPath)
    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        if (Test-Path $ExplicitPath) {
            return Get-Item -Path $ExplicitPath
        }
        return $null
    }
    return Get-ChildItem -Path "$env:APPDATA\MetaQuotes\Terminal\*\MQL5\Files\xauusd_bars.json" -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTimeUtc -Descending |
        Select-Object -First 1
}

$lastStamp = ""
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)

while ($true) {
    $src = Resolve-Mt5BarsFile -ExplicitPath $SourcePath
    if ($null -eq $src) {
        Write-Host ("[{0}] Waiting for MT5 MQL5\Files\xauusd_bars.json..." -f (Get-Date -Format "HH:mm:ss"))
    } else {
        $stamp = "{0}|{1}|{2}" -f $src.FullName, $src.LastWriteTimeUtc.Ticks, $src.Length
        if ($stamp -ne $lastStamp) {
            try {
                $raw = [System.IO.File]::ReadAllText($src.FullName, $utf8NoBom)
                $parsed = $raw | ConvertFrom-Json
                if ($null -ne $parsed.updated_at -and $null -ne $parsed.timeframes) {
                    $tmpPath = "$DestPath.tmp.$PID"
                    [System.IO.File]::WriteAllText($tmpPath, $raw, $utf8NoBom)
                    Move-Item -Force -Path $tmpPath -Destination $DestPath
                    $lastStamp = $stamp
                    Write-Host ("[{0}] Synced {1} -> {2} (updated_at={3})" -f `
                        (Get-Date -Format "HH:mm:ss"), $src.FullName, $DestPath, $parsed.updated_at)
                } else {
                    Write-Warning "Skipping incomplete JSON in $($src.FullName)"
                }
            } catch {
                Write-Warning "Sync error reading $($src.FullName): $_"
            }
        }
    }

    if ($Once) {
        break
    }
    Start-Sleep -Seconds ([math]::Max(5, $IntervalSeconds))
}
