# Running the core on Windows

Task Scheduler runs the core under its own local account. `fsx-server.exe` is not a Windows service, so do not register it with `sc.exe`.

| File | Purpose |
|---|---|
| `fsx-server.task.xml` | Starts `fsx-supervise.ps1` at boot |
| `fsx-supervise.ps1` | Runs the core, keeps the newest 20 logs in `logs\` beside the configuration, and restarts the core after a crash, at most three times an hour |
| `fsx-backup.task.xml` | Takes a verified backup every 10 minutes |

The files use the folders of the [installation guide](../../docs/installation.md#windows). Edit the paths first if yours differ.

## Register

In an elevated PowerShell:

```powershell
$Pass = Read-Host 'fsx password'
Register-ScheduledTask -TaskName 'FSX core demo' -Xml (Get-Content -Raw .\fsx-server.task.xml) -User "$env:COMPUTERNAME\fsx" -Password $Pass
Register-ScheduledTask -TaskName 'FSX backup demo' -Xml (Get-Content -Raw .\fsx-backup.task.xml) -User "$env:COMPUTERNAME\fsx" -Password $Pass
Remove-Variable Pass
Start-ScheduledTask -TaskName 'FSX core demo'
```

Leave the XML files without an encoding declaration, or `Register-ScheduledTask` refuses them. The `fsx` account needs the **Log on as a batch job** right.

## Stop

```powershell
C:\fsx\current\bin\fsx-server.exe stop --config C:\fsx\demo\fsx.toml
```

The core finishes its accepted work and exits, and the supervisor ends with it. **End** in Task Scheduler stops only the supervisor, not the core.

After exit code 2 the supervisor does not restart the core. `logs\supervisor.log` records the exit and the newest core log names the cause. Correct it and start the task again.
