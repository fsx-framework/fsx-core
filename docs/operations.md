# Operations

Every task is a command of `fsx-server`. The examples use:

```sh
FSX=/opt/fsx/current/bin/fsx-server
CFG=/etc/fsx/demo/fsx.toml
```

## Output

Each command prints one JSON object on standard output and writes log events, one JSON object per line, to standard error.

| Exit code | Meaning |
|---|---|
| 0 | Success |
| 1 | A runtime failure; a retry may help |
| 2 | You must change something |
| 3 | `resources sync` only: changes wait for approval |

## Commands

All take `--config FILE`, except `help` and `version`. Commands marked **stopped** take the world lock and run only while the core is stopped.

| Command | Purpose |
|---|---|
| `version` | Version, schema and wire versions |
| `check [--server-cfg PATH]` | Validate configuration, credentials and database without writing; also review `server.cfg` |
| `provision` | Create the credentials |
| `init` | Create the world |
| `serve` | Run the core |
| `stop` | Windows: drain and stop the core. On Linux, send `SIGTERM`. |
| `status [--backups DIR]` | Readiness report and warnings; name the backup folder if it is not `backups/` beside the configuration |
| `backup [--to DIR] [--verify]` | Back up a running or stopped world |
| `verify-backup --file FILE` | Check a backup |
| `restore --file FILE --staging EMPTY_DIR` | Restore into an empty folder |
| `migrate --plan` or `--apply` | List or apply schema changes (**stopped** to apply) |
| `credentials rotate` | Replace all credentials (**stopped**) |
| `reconcile` | Check every money, item and ownership invariant (**stopped**) |
| `resources sync --resources DIR [--apply] [--only NAME] [--prune]` | Review and approve the access that resources declare |
| `characters list [--account ID]` | Characters with their IDs |
| `characters restore`, `rename`, `delete` | Character administration (**stopped**) |
| `accounts slots --account ID --slots N` | Set the character slots of one account, 1–16 (**stopped**) |
| `bans list [--active]` | List bans |
| `bans add`, `bans remove` | Ban or unban an account (**stopped**) |
| `groups grant` | Add a character to a group (**stopped**) |
| `money open`, `inventory issue`, `shop stock`, `vehicles give` | Issue money, items, stock or a vehicle (**stopped**) |
| `era rotate`, `era prune` | Seal the open receipt era, or compact an old one (**stopped**) |

Commands that change the world need `--reason` or `--operator` and leave a permanent audit record. Repeating a grant with the same details changes nothing. Do not put personal data in a reason. `fsx-server help` shows the exact syntax.

## Start and stop

```sh
sudo systemctl restart fsx-server@demo
```

On a stop request the core refuses new work, finishes accepted work within `limits.drain_ms` and exits. `fsx_core` reconnects by itself and restores every player's session. The configuration is read only at start, so restart the core after a change, and run `check` first.

## Backups

`backup` copies a running world safely. The supplied timer takes a verified backup every 10 minutes. Copy backups and their `.json` manifests to another host; the core does not do that for you.

```sh
sudo -u fsx $FSX backup --config $CFG --to /var/backups/fsx/demo --verify
```

Never copy the database file of a running core.

### Restore

1. Stop the core.
2. Restore into a new, empty folder:

   ```sh
   sudo -u fsx install -d -m 0700 /var/lib/fsx/demo/restored
   sudo -u fsx $FSX restore --config $CFG --file <backup>.fsxbak --staging /var/lib/fsx/demo/restored
   ```

3. Set `storage.path` to `/var/lib/fsx/demo/restored/world.sqlite3`.
4. Run `check` and `reconcile`, then start the core.

Changes made after the backup are lost. Operations from before the restore can still be looked up, but not repeated. Keep the old world until you are satisfied.

## Upgrades

1. Verify and unpack the new release beside the current one.
2. Stop the core and take a verified backup.
3. Run the new release's `migrate --plan`, then `migrate --apply`. It takes its own snapshot first.
4. Point `current` at the new release and install its `fsx_core` resource.
5. On Linux with systemd, install the new `packaging/linux/fsx-server@.service`.
6. Run `check`, start the core, and check a login and a balance.

To go back before players return, point `current` at the old release and restore the backup from step 2. Once the new release has accepted changes, repair forward instead: the old backup does not hold them.

## Credentials

Credentials last 90 days, and the core renews them after 45. It writes the new ones into the same `adapter.cfg`, and FXServer loads them when it starts. The old ones keep working for their remaining days, so restart FXServer at least once in that time.

- Give FXServer's account read access to `adapter.cfg`. Do not make it the owner, or the core cannot write the file.
- Does `server.cfg` run a copy of `adapter.cfg`? Copy the new file there.
- In the last 14 days of the credentials it uses, `fsx_core` writes a line into the FXServer console.

`renew_credentials = false` in [`[adapter]`](configuration.md#adapter) turns this off. `status` then reports `credentials_expiring` in the last 14 days, and after that the core does not start until you renew them.

Renew them yourself at once if a key may have leaked:

```sh
sudo systemctl stop fsx-server@demo
sudo -u fsx $FSX credentials rotate --config $CFG
sudo systemctl start fsx-server@demo
```

The old credentials stop working at once. Restart FXServer to load the new `adapter.cfg`.

## Resource access

Set `resource_policy = "resources.approved.toml"` in `fsx.toml`. Then review and approve what the resources declare in their manifests:

```sh
fsx-server resources sync --config $CFG --resources server-data/resources                         # show the plan
fsx-server resources sync --config $CFG --resources server-data/resources --apply --only my_shop  # approve one
```

Restart the core afterwards. To set your own limits, write the resource's table in `fsx.toml` instead; a resource is defined in one place only.

## Quick calls

`fsx_core` keeps open [quick calls](scripting.md#quick-calls) in `.quick-calls.json` in its folder when it stops, and sends them at the next start. Do not delete the file or replace the folder while it holds entries, and start `fsx_core` once before `era rotate`: the core refuses changes of an earlier era.

If the core refuses a change that was already answered, for example because its grant was removed meanwhile, the player's money and items go back to what the core has. The console then shows one line with the event `quick.refused`.

## Monitoring

Alert on these:

| Signal | Meaning |
|---|---|
| `status` exits 2 | The core cannot serve |
| `credentials_expiring`, `backup_old`, `no_backup` in `status` | Act before it becomes an outage |
| Event `storage.flush` at start, with advice | The disk needs 10 ms or more for each commit. Use local SSD storage. |
| Event `link.pressure` | Calls are being refused; the event gives the reason and queue sizes |
| Calls refused `UNAVAILABLE` | Often low disk space: below `storage.reserve_mib` the core refuses changes |
| `reconcile` exits 2 | An invariant is broken. Stop, keep the files and investigate. |

Set `FSX_TIMING=1` in the core's environment to add time per command to the link events.
