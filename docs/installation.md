# Installation

This guide installs one world, named `demo`, for production. A world is one server's data: its characters, money, items and settings. For Pterodactyl, Pelican or Docker, see [Containers and panels](containers.md).

The core runs beside FXServer on the same host and starts first. Keep the release, the configuration, the data and the backups in separate places:

| | Linux | Windows |
|---|---|---|
| Releases (read-only) | `/opt/fsx/releases/<release>/` | `C:\fsx\releases\<release>\` |
| Release in use | `/opt/fsx/current` (symlink) | `C:\fsx\current` (junction) |
| Configuration and credentials | `/etc/fsx/demo/` | `C:\fsx\demo\` |
| World data | `/var/lib/fsx/demo/` | `C:\fsx\demo\data\` |
| Backups | `/var/backups/fsx/demo/` | another volume if possible |

## Verify the download

Each release archive comes with a `.sha256` checksum and a `.minisig` signature. The public key is [`packaging/minisign.pub`](../packaging/minisign.pub).

```sh
minisign -Vm fsx-<version>-linux-x86_64.tar.gz -p minisign.pub
sha256sum -c fsx-<version>-linux-x86_64.tar.gz.sha256
```

## Linux

Create the account and folders, and unpack the release:

```sh
sudo useradd --system --home-dir /var/lib/fsx --shell /usr/sbin/nologin fsx
sudo install -d -m 0755 /opt/fsx/releases
sudo tar -xzf fsx-<version>-linux-x86_64.tar.gz -C /opt/fsx/releases
sudo ln -sfn /opt/fsx/releases/fsx-<version>-linux-x86_64 /opt/fsx/current

sudo install -d -m 0750 -o root -g fsx /etc/fsx/demo
sudo install -d -m 0700 -o fsx -g fsx /etc/fsx/demo/credentials /var/lib/fsx/demo /var/backups/fsx/demo
sudo install -m 0640 -o root -g fsx /opt/fsx/current/config/fsx.example.toml /etc/fsx/demo/fsx.toml
```

Edit `/etc/fsx/demo/fsx.toml`. Set `storage.path = "/var/lib/fsx/demo/world.sqlite3"`, then your groups, items and resources ([Configuration](configuration.md)). Create the credentials and the world:

```sh
FSX=/opt/fsx/current/bin/fsx-server; CFG=/etc/fsx/demo/fsx.toml
sudo -u fsx $FSX provision --config $CFG
sudo -u fsx $FSX init --config $CFG
sudo -u fsx $FSX check --config $CFG
```

Start the core and the backup timer:

```sh
sudo cp /opt/fsx/current/supervisor/linux/* /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now fsx-server@demo fsx-backup@demo.timer
journalctl -u fsx-server@demo -o cat | grep '"event":"listening"'
```

## Windows

In an elevated PowerShell, create the account and folders, and unpack the release:

```powershell
$Release = 'C:\fsx\releases\fsx-<version>-windows-x86_64'
$World = 'C:\fsx\demo'; $Cfg = "$World\fsx.toml"; $Backups = 'D:\fsx-backups\demo'
$Fsx = 'C:\fsx\current\bin\fsx-server.exe'

New-LocalUser -Name fsx -Password (Read-Host -AsSecureString 'fsx password') -PasswordNeverExpires
New-Item -ItemType Directory -Force -Path C:\fsx\releases, "$World\data", $Backups | Out-Null
Expand-Archive fsx-<version>-windows-x86_64.zip -DestinationPath C:\fsx\releases
New-Item -ItemType Junction -Path C:\fsx\current -Target $Release

icacls $Release /inheritance:r /grant:r "Administrators:(OI)(CI)F" "fsx:(OI)(CI)RX"
foreach ($dir in $World, $Backups) {
    icacls $dir /inheritance:r /grant:r "fsx:(OI)(CI)M" "Administrators:(OI)(CI)F"
}
Copy-Item C:\fsx\current\config\fsx.example.toml $Cfg
```

Edit `fsx.toml`, then create the credentials and the world:

```powershell
& $Fsx provision --config $Cfg
& $Fsx init --config $Cfg
& $Fsx check --config $Cfg
```

Register the core and its backups with Task Scheduler, as [`packaging/windows/README.md`](../packaging/windows/README.md) describes.

## Connect FXServer

1. Copy `resources/fsx_core` into your server's resources. Copy the examples from `resources/[fsx_examples]` if you want them.
2. Give the FXServer account read access to `credentials/<profile>/adapter/adapter.cfg`, and no other account. The core stays the owner, because it [renews the credentials](operations.md#credentials) in this file. Keep it outside your resources.
3. Start FXServer with `+set onesync on`, and add to `server.cfg`:

```cfg
exec /etc/fsx/demo/credentials/demo-local/adapter/adapter.cfg

# Let fsx_core give players their group, job and staff principals.
add_ace resource.fsx_core command.add_principal allow
add_ace resource.fsx_core command.remove_principal allow

ensure fsx_core
ensure fsx_text        # shows text to players
ensure fsx_selector    # character selection
```

Use forward slashes in the path on Windows. The FXServer console shows `"event":"link","state":"active"` once the adapter is connected.

`fsx_core` reads the credential once and then clears it. Run the `exec` line again before you restart `fsx_core`.

## First staff and money

The core never creates money or memberships from configuration. Stop the core and use the audited commands:

```sh
sudo systemctl stop fsx-server@demo
sudo -u fsx $FSX characters list --config $CFG
sudo -u fsx $FSX groups grant --config $CFG --character <id> --group medic --grade 2 --reason "first supervisor" --operator ops
sudo systemctl start fsx-server@demo
```

## If the core does not start

The core checks everything before its first write. Exit code 2 means that you must change something; the message names it.

| Message contains | What to do |
|---|---|
| `config line N` or a key name | Correct that key |
| `does not exist` | Create the data folder, then run `init` |
| `module X requires Y`, `needs module` | Enable the module or remove the setting that needs it |
| `credentials:`, `core key:`, `core certificate:` | Run `provision` for a new installation, or `credentials rotate` for an expired or damaged one |
| `held by another process` | Another core or command is using this world. Stop it first. |
| `belongs to world` | The configuration points at another world's database |
| `this build needs` | Take a backup, then run `migrate --plan` and `migrate --apply` |
| `newer than this build supports` | Use the matching release |
| `still has N member(s)`, `cannot be removed` | Something in use was removed from the configuration. Put it back. |

Exit code 1 with `listen` means that the port is in use.
