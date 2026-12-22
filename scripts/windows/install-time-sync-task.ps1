# Register an elevated scheduled task that forces Windows Time Service to
# resync (NTP) on startup, logon, wake from sleep/Modern Standby, and when
# network connectivity returns. Run this script as Administrator.
$ErrorActionPreference = "Stop"

$logPath = Join-Path $env:TEMP "xauusd-time-sync-setup.log"
function Write-Log([string]$message) {
  $line = "[{0}] {1}" -f (Get-Date).ToString("yyyy-MM-dd HH:mm:ss"), $message
  Add-Content -LiteralPath $logPath -Value $line -Encoding UTF8
  Write-Host $line
}

try {
  Set-Content -LiteralPath $logPath -Value "" -Encoding UTF8
  Write-Log "Starting Windows time sync setup (admin=$(([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)))"

  # 1) Make sure the Windows Time service is always available.
  Set-Service -Name w32time -StartupType Automatic
  Start-Service -Name w32time -ErrorAction SilentlyContinue
  Set-ItemProperty -Path "HKLM:\SYSTEM\CurrentControlSet\Services\W32Time\Parameters" -Name Type -Value NTP
  Set-ItemProperty -Path "HKLM:\SYSTEM\CurrentControlSet\Services\W32Time\Parameters" -Name NtpServer -Value "time.windows.com,0x9"
  Set-ItemProperty -Path "HKLM:\SYSTEM\CurrentControlSet\Services\W32Time\TimeProviders\NtpClient" -Name Enabled -Value 1 -Type DWord
  # Enable the NetworkProfile operational log so network-connected events can trigger a resync.
  & wevtutil.exe sl "Microsoft-Windows-NetworkProfile/Operational" /e:true | Out-Null
  Write-Log "w32time configured: Automatic + NTP time.windows.com,0x9; NetworkProfile log enabled"

  # 2) Build the scheduled task. Event triggers:
  #    - Kernel-Power 107 (resume from sleep) / 507 (exit Modern Standby)
  #    - Power-Troubleshooter 1 (resume details)
  #    - NetworkProfile 10000 (network connected) so a failed offline resync retries.
  $taskName = "XAUUSD-TimeSync-OnWake"
  $action = New-ScheduledTaskAction -Execute "powershell.exe" `
    -Argument '-NoProfile -NonInteractive -WindowStyle Hidden -Command "Start-Service w32time -ErrorAction SilentlyContinue; w32tm /resync /force"'

  $subscription = @'
<QueryList>
  <Query Id="0" Path="System">
    <Select Path="System">*[System[Provider[@Name='Microsoft-Windows-Kernel-Power'] and (EventID=107 or EventID=507)]]</Select>
    <Select Path="System">*[System[Provider[@Name='Microsoft-Windows-Power-Troubleshooter'] and EventID=1]]</Select>
  </Query>
  <Query Id="1" Path="Microsoft-Windows-NetworkProfile/Operational">
    <Select Path="Microsoft-Windows-NetworkProfile/Operational">*[System[EventID=10000]]</Select>
  </Query>
</QueryList>
'@
  $eventTriggerClass = Get-CimClass -Namespace Root/Microsoft/Windows/TaskScheduler -ClassName MSFT_TaskEventTrigger
  $eventTrigger = New-CimInstance -CimClass $eventTriggerClass -ClientOnly
  $eventTrigger.Enabled = $true
  $eventTrigger.Subscription = $subscription

  $repeatTrigger = New-ScheduledTaskTrigger -Once -At ((Get-Date).AddMinutes(1)) `
    -RepetitionInterval (New-TimeSpan -Minutes 15) -RepetitionDuration (New-TimeSpan -Days 3650)
  $triggers = @(
    (New-ScheduledTaskTrigger -AtStartup),
    (New-ScheduledTaskTrigger -AtLogOn),
    $repeatTrigger,
    $eventTrigger
  )
  $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries `
    -StartWhenAvailable -MultipleInstances IgnoreNew -ExecutionTimeLimit (New-TimeSpan -Minutes 2) -Hidden
  $principal = New-ScheduledTaskPrincipal -UserId "SYSTEM" -LogonType ServiceAccount -RunLevel Highest

  Register-ScheduledTask -TaskName $taskName -Action $action -Trigger $triggers `
    -Settings $settings -Principal $principal -Description "Force Windows NTP resync after wake/sleep/network connect for XAUUSD local bot." -Force | Out-Null
  Write-Log "Registered scheduled task $taskName"

  # 3) Run once now and verify.
  Start-ScheduledTask -TaskName $taskName
  Start-Sleep -Seconds 4
  $info = Get-ScheduledTaskInfo -TaskName $taskName
  Write-Log ("Task last run: {0}; result=0x{1:X}; next run: {2}" -f $info.LastRunTime, $info.LastTaskResult, $info.NextRunTime)
  Write-Log "--- w32tm status after run ---"
  $status = & w32tm /query /status 2>&1
  Add-Content -LiteralPath $logPath -Value ($status -join "`n") -Encoding UTF8
  Write-Log "DONE"
} catch {
  Write-Log ("ERROR: " + $_.Exception.Message)
  exit 1
}
