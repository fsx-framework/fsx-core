# SPDX-License-Identifier: Apache-2.0
# Supervises one FSX core under Task Scheduler (see README.md beside this
# file). Task Scheduler only retries a task that fails to launch, and it
# discards standard error, where the core writes its JSON events. This script
# is the task's action:
#
# - runs `fsx-server serve --config <Config>` and writes the core's events to
#   <LogDir>\core-<start time>.log, keeping the newest <KeepLogs> files;
# - exit 0 (a clean stop through `fsx-server stop`) ends supervision;
# - exit 2 (the operator must change something) ends supervision with 2 and
#   is never retried, as on Linux;
# - any other exit is retried after <RetrySeconds>, at most <MaxRestarts>
#   times within an hour; past that it ends with 1.
#
# Task Scheduler's End stops this script only: the core keeps running. Stop
# the core with `fsx-server stop` first, as README.md says.
param(
    [Parameter(Mandatory = $true)] [string] $Exe,
    [Parameter(Mandatory = $true)] [string] $Config,
    [string] $LogDir = '',
    [int] $RetrySeconds = 60,
    [int] $MaxRestarts = 3,
    [int] $KeepLogs = 20
)
$ErrorActionPreference = 'Stop'
if (-not $LogDir) { $LogDir = Join-Path (Split-Path -Parent $Config) 'logs' }
New-Item -ItemType Directory -Force -Path $LogDir | Out-Null

function Note([string]$Event, [hashtable]$Fields) {
    $line = [ordered]@{ event = $Event; t = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds() } + $Fields |
        ConvertTo-Json -Compress
    Add-Content -Path (Join-Path $LogDir 'supervisor.log') -Value $line
}

function Prune {
    Get-ChildItem -Path $LogDir -Filter 'core-*.log' | Sort-Object Name -Descending |
        Select-Object -Skip $KeepLogs | Remove-Item -Force -ErrorAction SilentlyContinue
    Get-ChildItem -Path $LogDir -Filter 'core-*.out' | Sort-Object Name -Descending |
        Select-Object -Skip $KeepLogs | Remove-Item -Force -ErrorAction SilentlyContinue
}

$restarts = New-Object System.Collections.Generic.List[DateTime]
while ($true) {
    $stamp = (Get-Date).ToUniversalTime().ToString('yyyyMMddTHHmmssfffZ')
    $err = Join-Path $LogDir "core-$stamp.log"
    $out = Join-Path $LogDir "core-$stamp.out"
    Prune
    Note 'supervisor.start' @{ log = (Split-Path -Leaf $err) }
    $p = Start-Process -FilePath $Exe -ArgumentList 'serve', '--config', "`"$Config`"" `
        -RedirectStandardError $err -RedirectStandardOutput $out -NoNewWindow -PassThru
    $null = $p.Handle # keep the handle so ExitCode is available after exit
    $p.WaitForExit()
    $code = $p.ExitCode
    if ($code -eq 0) {
        Note 'supervisor.stopped' @{ exit = 0 }
        exit 0
    }
    if ($code -eq 2) {
        Note 'supervisor.refused' @{ exit = 2; action = 'fix the reason in the log, then start the task again' }
        exit 2
    }
    $now = Get-Date
    $cutoff = $now.AddHours(-1)
    $restarts.RemoveAll([Predicate[DateTime]] { param($t) $t -lt $cutoff }) | Out-Null
    if ($restarts.Count -ge $MaxRestarts) {
        Note 'supervisor.gave_up' @{ exit = $code; restartsLastHour = $restarts.Count }
        exit 1
    }
    $restarts.Add($now)
    Note 'supervisor.restart' @{ exit = $code; inSeconds = $RetrySeconds; restartsLastHour = $restarts.Count }
    Start-Sleep -Seconds $RetrySeconds
}
