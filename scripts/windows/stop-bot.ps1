$ErrorActionPreference = "Stop"

$root = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
Set-Location $root

# Stop Exness API exporter (if running).
Get-CimInstance Win32_Process -Filter "Name='node.exe'" -ErrorAction SilentlyContinue | Where-Object {
  $_.CommandLine -and ($_.CommandLine -match 'exness_api_exporter\.mjs')
} | ForEach-Object {
  Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
}

# Stop legacy MT5 Python exporter (if still running).
Get-CimInstance Win32_Process -Filter "Name='python.exe'" -ErrorAction SilentlyContinue | Where-Object {
  $_.CommandLine -and ($_.CommandLine -match 'exness_exporter\.py')
} | ForEach-Object {
  Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
}

# Stop Rust exporter + API inside WSL (ignore errors), then terminate the WSL distro to free RAM.
$ErrorActionPreference = "Continue"
wsl -d xauusd -u root -e /opt/xauusd/stop-exporter.sh 2>$null | Out-Null
wsl -d xauusd -u root -e /opt/xauusd/stop-api.sh 2>$null | Out-Null
wsl --terminate xauusd 2>$null | Out-Null
$ErrorActionPreference = "Stop"

# Stop the Exness MT5 terminal launched for data export.
$mt5 = "C:\Program Files\MetaTrader 5 EXNESS\terminal64.exe"
Get-Process terminal64 -ErrorAction SilentlyContinue | Where-Object {
  $_.Path -and ($_.Path -ieq $mt5)
} | ForEach-Object {
  try {
    if (-not $_.CloseMainWindow()) { Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue }
    else { Start-Sleep -Milliseconds 800; if (-not $_.HasExited) { Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue } }
  } catch {}
}

Write-Host "XAU/USD local bot stopped (Rust exporter + legacy exporters + API + WSL + MT5). Data/state kept in WSL /opt/xauusd/data."
