<#
.SYNOPSIS
  Keeps HexDB's Cargo build cache (target\) from filling the disk.

.DESCRIPTION
  Incremental debug builds and test binaries pile up in target\debug: every
  change, feature set and test file leaves new artifacts that Cargo never
  removes. This script measures target\debug and the drive's free space, and
  when the cache is over -MaxGB or the drive is under -MinFreeGB, it runs
  `cargo clean --profile dev`. Everything it removes is rebuilt on demand.
  target\release is never touched (a running server may be using it).
  A build in progress (cargo or rustc running) postpones the cleanup.

  Run it by hand, or register it as a daily Windows scheduled task:
    powershell -ExecutionPolicy Bypass -File scripts\clean-target.ps1 -Register
    powershell -ExecutionPolicy Bypass -File scripts\clean-target.ps1 -Unregister

  Each run is logged to %LOCALAPPDATA%\HexDB\clean-target.log.

.PARAMETER MaxGB
  Clean when target\debug is larger than this (default 100).

.PARAMETER MinFreeGB
  Clean when the drive has less free space than this (default 50).

.PARAMETER Force
  Clean regardless of the limits.
#>
param(
    [double]$MaxGB = 100,
    [double]$MinFreeGB = 50,
    [switch]$Force,
    [switch]$Register,
    [switch]$Unregister,
    [string]$At = "04:00"
)

$ErrorActionPreference = "Stop"
$TaskName = "HexDB build cache cleanup"
$Root = Split-Path -Parent $PSScriptRoot
$Debug = Join-Path $Root "target\debug"
$LogDir = Join-Path $env:LOCALAPPDATA "HexDB"
$Log = Join-Path $LogDir "clean-target.log"

function Write-Log([string]$Message) {
    if (-not (Test-Path $LogDir)) { New-Item -ItemType Directory -Force $LogDir | Out-Null }
    $line = "{0}  {1}" -f (Get-Date -Format "yyyy-MM-dd HH:mm:ss"), $Message
    Add-Content -Path $Log -Value $line -Encoding UTF8
    Write-Output $line
}

function Get-FolderGB([string]$Path) {
    if (-not (Test-Path $Path)) { return 0 }
    $bytes = 0L
    foreach ($file in [System.IO.Directory]::EnumerateFiles($Path, "*", [System.IO.SearchOption]::AllDirectories)) {
        try { $bytes += (New-Object System.IO.FileInfo $file).Length } catch { }
    }
    return [math]::Round($bytes / 1GB, 1)
}

if ($Unregister) {
    Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false -ErrorAction SilentlyContinue
    Write-Output "Removed the scheduled task '$TaskName'."
    return
}

if ($Register) {
    $action = New-ScheduledTaskAction -Execute "powershell.exe" -Argument ("-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File `"{0}`" -MaxGB {1} -MinFreeGB {2}" -f $PSCommandPath, $MaxGB, $MinFreeGB)
    $trigger = New-ScheduledTaskTrigger -Daily -At $At
    # Runs when the machine was off at the scheduled time, as soon as it can.
    $settings = New-ScheduledTaskSettingsSet -StartWhenAvailable -DontStopIfGoingOnBatteries -AllowStartIfOnBatteries -ExecutionTimeLimit (New-TimeSpan -Hours 1)
    Register-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger -Settings $settings -Description "Cleans HexDB's target\debug when it passes $MaxGB GB or the drive has under $MinFreeGB GB free (scripts\clean-target.ps1)." -Force | Out-Null
    Write-Output "Registered '$TaskName': daily at $At (or at the next chance after), limits $MaxGB GB / $MinFreeGB GB free. Log: $Log"
    return
}

$drive = (Get-Item $Root).PSDrive
$freeGB = [math]::Round((Get-PSDrive $drive.Name).Free / 1GB, 1)
$debugGB = Get-FolderGB $Debug

if (-not $Force -and $debugGB -le $MaxGB -and $freeGB -ge $MinFreeGB) {
    Write-Log ("OK: target\debug {0} GB (limit {1}), {2}: {3} GB free (minimum {4}). Nothing to do." -f $debugGB, $MaxGB, $drive.Name, $freeGB, $MinFreeGB)
    return
}

$building = Get-Process -Name cargo, rustc -ErrorAction SilentlyContinue
if ($building) {
    Write-Log ("POSTPONED: target\debug {0} GB, {1}: {2} GB free, but a build is running (cargo/rustc). Next run will try again." -f $debugGB, $drive.Name, $freeGB)
    return
}

Write-Log ("CLEANING: target\debug {0} GB (limit {1}), {2}: {3} GB free (minimum {4})." -f $debugGB, $MaxGB, $drive.Name, $freeGB, $MinFreeGB)
Push-Location $Root
try {
    $cargo = Get-Command cargo -ErrorAction SilentlyContinue
    if ($cargo) {
        & $cargo.Source clean --profile dev 2>&1 | ForEach-Object { "$_" } | Out-Null
    } else {
        Remove-Item -Recurse -Force $Debug -ErrorAction SilentlyContinue
    }
} finally {
    Pop-Location
}
$after = [math]::Round((Get-PSDrive $drive.Name).Free / 1GB, 1)
Write-Log ("DONE: {0}: {1} GB free now (was {2})." -f $drive.Name, $after, $freeGB)
