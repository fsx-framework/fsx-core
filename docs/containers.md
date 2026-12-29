# Containers and panels

On a panel such as Pterodactyl or Pelican every server is a container. The core runs in the same container as FXServer and starts and stops with it. Every server has its own core and its own world.

[FSX Starter](https://github.com/fsx-framework/fsx-starter) does the steps on this page for you and brings the FSX packages with it.

## Pterodactyl and Pelican

You need a server that already runs with the FiveM egg, and access to the admin area of the panel.

1. **Upload:** stop the server. Upload `fsx-<version>-linux-x86_64.tar.gz` under **Files**, unarchive it and rename the new folder to `fsx`.
2. **Start command:** in the admin area, open the server's **Startup** page and put this in front of the start command. Leave the rest as it is:

   ```sh
   exec bash fsx/supervisor/linux/fsx-container.sh
   ```

   If the server runs without txAdmin, also add `+set onesync on` at the end.
3. **Resources:** move `fsx_core` and `[fsx_examples]` from `fsx/resources` to the server's `resources` folder. With txAdmin, that folder is in `txData/<name>/`.
4. **server.cfg:** add these lines, with txAdmin in its **CFG Editor**:

   ```cfg
   exec /home/container/fsx-world/credentials/demo-local/adapter/adapter.cfg

   # Let fsx_core give players their group, job and staff principals.
   add_ace resource.fsx_core command.add_principal allow
   add_ace resource.fsx_core command.remove_principal allow

   ensure fsx_core
   ensure fsx_text        # shows text to players
   ensure fsx_selector    # character selection
   ```
5. **Start** the server. The console shows `"event":"link","state":"active"` once FXServer is connected to the core.

The first start creates the folder `fsx-world` with the configuration, the credentials, the world and its backups. To change the [configuration](configuration.md), edit `fsx-world/fsx.toml` and restart the server.

### Packages

Upload a package into `resources` and follow its own guide. Where the guide runs `fsx-server resources sync`, type this in the console of the panel, then restart the server:

```
fsx resources sync --resources resources --apply
```

It approves the access of every package in the folder. Leave `--apply` out to see the list first. With txAdmin, the folder is `txData/<name>/resources`. The line `resource_policy` is on already.

### Commands

A console line that starts with `fsx` runs a [command of the core](operations.md#commands), without `--config`:

```
fsx characters list
fsx groups grant --character <character ID> --group police --grade 2 --reason "first chief" --operator <your name>
```

For commands that need a stopped core, the core pauses and starts again by itself. Run them while nobody plays. The console is the one of the panel, not the live console of txAdmin.

### Stop and crash

The panel's stop button ends FXServer first and then the core. If the core crashes, it starts again within a few seconds and `fsx_core` reconnects by itself.

### Backups

A verified backup goes to `fsx-world/backups` every 10 minutes, and the newest 72 stay. Copy them to another machine as well. To go back, [restore](operations.md#restore) one of these files. The database in a panel backup that was made while the server ran may be incomplete.

### Updates

1. Stop the server.
2. Delete the folder `fsx` and upload the new release in its place. Keep `fsx-world`.
3. Replace `fsx_core` in the server's resources with the one of the new release.
4. Start the server. If the world needs an update, the script makes a backup first.

The core renews its credentials every 45 days, and FXServer loads them when it starts. Restart the server at least once a month.

### Settings

Set them in the start command: `exec env FSX_BACKUP_KEEP=144 bash fsx/supervisor/linux/fsx-container.sh ...`

| Variable | Default | Meaning |
|---|---|---|
| `FSX_WORLD` | `fsx-world` in the server's folder | Folder of the world |
| `FSX_BACKUP_MINUTES` | `10` | Minutes between two backups, `0` for none |
| `FSX_BACKUP_KEEP` | `72` | Number of backups that stay |

## Docker Compose

Without a command after it, the script runs the core alone. FXServer then shares the network of the core's container:

```yaml
services:
  fsx:
    image: debian:13-slim
    command: bash /fsx/supervisor/linux/fsx-container.sh
    environment:
      FSX_WORLD: /fsx-world
    user: "1000:1000"
    restart: unless-stopped
    ports: # of FXServer
      - "30120:30120/tcp"
      - "30120:30120/udp"
    volumes:
      - ./fsx:/fsx:ro
      - ./fsx-world:/fsx-world
    healthcheck:
      test: ["CMD", "bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/32140"]
      start_period: 30s
      start_interval: 1s

  fivem:
    image: # your FXServer image, with its own settings and volumes
    network_mode: service:fsx
    user: "1000:1000"
    depends_on:
      fsx:
        condition: service_healthy
    volumes:
      - ./fsx-world/credentials/demo-local/adapter:/fsx-adapter:ro
```

Unpack the release into `fsx`, create the folder `fsx-world` for user 1000 and use `exec /fsx-adapter/adapter.cfg` in `server.cfg`. Restart both services at least once a month: the core renews its credentials, and FXServer loads them when it starts.

## Other images

The core needs glibc 2.34 or newer, as in Debian 12 and Ubuntu 22.04. It does not run in Alpine images; give it a container of its own there.
