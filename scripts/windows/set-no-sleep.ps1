# Disable automatic sleep / hibernate / display-off / disk-off on all Windows
# power schemes so the XAUUSD bot + MT5 + WSL keep running 24/7.
# Run as Administrator (UAC). Works on Modern Standby (S0) laptops where
# display-off can also enter Modern Standby.
$ErrorActionPreference = "Stop"

$logPath = Join-Path $env:TEMP "xauusd-no-sleep-setup.log"
function Write-Log([string]$message) {
  $line = "[{0}] {1}" -f (Get-Date).ToString("yyyy-MM-dd HH:mm:ss"), $message
  Add-Content -LiteralPath $logPath -Value $line -Encoding UTF8
  Write-Host $line
}

try {
  Set-Content -LiteralPath $logPath -Value "" -Encoding UTF8
  Write-Log "Starting no-sleep setup (admin=$(([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)))"

  $schemeLines = & powercfg /list
  $schemes = @()
  foreach ($line in $schemeLines) {
    if ($line -match '([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})') {
      $schemes += $Matches[1]
    }
  }
  $schemes = $schemes | Select-Object -Unique
  Write-Log ("Found schemes: " + ($schemes -join ", "))

  $settings = @(
    @("SUB_SLEEP", "STANDBYIDLE"),    # Sleep after
    @("SUB_SLEEP", "HIBERNATEIDLE"),  # Hibernate after
    @("SUB_SLEEP", "HYBRIDSLEEP"),    # Allow hybrid sleep
    @("SUB_VIDEO", "VIDEOIDLE"),      # Turn off display after
    @("SUB_DISK",  "DISKIDLE")        # Turn off hard disk after
  )

  foreach ($scheme in $schemes) {
    foreach ($s in $settings) {
      & powercfg /setacvalueindex $scheme $s[0] $s[1] 0 | Out-Null
      & powercfg /setdcvalueindex $scheme $s[0] $s[1] 0 | Out-Null
    }
    Write-Log "Set Never (AC+DC): sleep, hibernate, hybrid sleep off, display off, disk off for scheme $scheme"
  }

  $activeLine = & powercfg /getactivescheme
  if ($activeLine -match '([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})') {
    $active = $Matches[1]
    & powercfg /setactive $active | Out-Null
    Write-Log "Re-applied active scheme $active"
  }

  Write-Log "--- verify active scheme ---"
  foreach ($item in @(
    @("Sleep after", "SUB_SLEEP", "STANDBYIDLE"),
    @("Hibernate after", "SUB_SLEEP", "HIBERNATEIDLE"),
    @("Display off after", "SUB_VIDEO", "VIDEOIDLE"),
    @("Disk off after", "SUB_DISK", "DISKIDLE")
  )) {
    $q = & powercfg /q SCHEME_CURRENT $item[1] $item[2] 2>&1 | Out-String
    $ac = if ($q -match 'Current AC Power Setting Index:\s*(0x[0-9a-fA-F]+)') { $Matches[1] } else { "?" }
    $dc = if ($q -match 'Current DC Power Setting Index:\s*(0x[0-9a-fA-F]+)') { $Matches[1] } else { "?" }
    Write-Log ("{0}: AC={1} DC={2}" -f $item[0], $ac, $dc)
  }
  Write-Log "DONE"
} catch {
  Write-Log ("ERROR: " + $_.Exception.Message)
  exit 1
}
