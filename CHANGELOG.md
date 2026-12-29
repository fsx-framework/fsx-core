# Changelog

FSX Core follows [semantic versioning](https://semver.org).

## 1.2.0

- **Quick calls are on by default:** simple changes of money, items and stored data are answered at once and saved right after. `[adapter] quick_calls = false` makes scripts wait for the disk, as before.
- **More quick calls:** unique items, items from a certain slot (`FSX.inventory.take`) and item details (`FSX.inventory.setMetadata`). [Scripting](docs/scripting.md#quick-calls) lists all of them.
- **Credentials renew themselves:** the core makes new ones after half of their time, and also when they have run out. The old ones work until then, and FXServer loads the new ones at its next start. [Operations](docs/operations.md#credentials)
- **Vehicles:** a restart of `fsx_core` keeps the link between spawned vehicles and their records. `fromEntity`, `entityOf` and `despawn` go on working.
- **Starter items:** may be unique, for example an ID card.
- **Stash limit:** a manifest can ask for it with `fsx_stash_limit`.
- **`fsx-server check`:** `daysLeft` below 0 shows for how long credentials have been over.

Before you upgrade:

- Update the core and `fsx_core` together. `fsx_core` 1.0.4 and older cannot connect to this core.
- With quick calls, a crash of FXServer or a power loss can lose the changes of the last moments. Set `quick_calls = false` if every change must be on disk before a script goes on.
- FXServer's account needs read access to `adapter.cfg`. Do not make it the owner: the core writes the new credentials into this file.
- On Linux with systemd, install the new `fsx-server@.service`. The old one does not let the core write its credentials.

## 1.1.2

- **Pterodactyl and Pelican:** a start script runs the core and FXServer in one container. It creates the world, makes backups, renews the credentials and stops both in order. The console of the panel runs the commands of the core. [Containers and panels](docs/containers.md) also covers Docker Compose.

## 1.1.1

- **Credentials:** new credentials last 90 days instead of 30, and the FXServer console tells you from 14 days before they run out.

Credentials you already have keep their 30 days. [Renew them](docs/operations.md#credentials) once after the upgrade to get 90.

## 1.1.0

- **Faster answers:** they reach scripts as soon as the core has them instead of on the server's next frame. `FSX.inventory.count`, `has` and `canCarry` answer from memory when `fsx_core` [tracks the bags](docs/scripting.md#reading).
- **Quick calls:** with `[adapter] quick_calls = true`, simple changes of money, items and stored data are answered at once and saved right after. Off by default. [Scripting](docs/scripting.md#quick-calls) lists the calls and what a crash can lose.
- **Resource-level calls:** pay, charge and read any character or group, register and transfer any vehicle, and add, take and list items in your own stashes and in vehicles, without a player: `FSX.money.payAny`, `chargeAny`, `balanceAny`, `FSX.vehicles.registerAny`, `transferAny`, `FSX.inventory.grantTo`, `takeFrom`, `listContainer`. Each has its own grant.
- **Limits are optional:** `pay_per_hour`, `pay_per_call` and `economy.clearing_floor` limit new money only when you set them. `vehicles_per_hour` takes `"*"` for all other models.
- **Groups:** `manager_min_grade` may be left out for a group that no grade manages.
- **Configuration:** the file may be up to 1 MiB.
- **Stash events:** `inventory.container` also reaches the resource that defined a stash with `FSX.stash.define`.
- **Disk errors:** when a change cannot be written to disk, the core stops before it answers.
- **Character slots:** `identity.character_slots` sets how many characters each player can have, from 1 to 16. Without it the limit is 16 instead of 4, and a character script sets a lower one. `FSX.accountSlots` also tells whether the number was set for that player alone.

Before you upgrade:

- Without `pay_per_hour`, `money.pay` was refused and is now unlimited. Without `economy.clearing_floor`, no money could be created and now there is no limit. Set them if you want a limit.
- Without `identity.character_slots`, players can have 16 characters instead of 4. Set it to `4` to keep the old number.
- A loop that calls `FSX.inventory.count`, `has` or `canCarry` needs its own `Wait`.

## 1.0.4

- **Vehicle properties:** `FSX.vehicles.register` and `setProps` take the properties of every vehicle model from `FSX.client.getVehicleProps`.
- **Configuration guide:** staff roles need `moderation.read` for `fsx_core`.

## 1.0.3

- **Invoices:** creating, paying or cancelling an invoice of a resource (`FSX.invoice.createAny`) keeps the link to the core open.
- **Data stores:** a value may be nested at most 6 deep, and every stored value can be read again.
- **Restart of `fsx_core`:** packages keep their event handlers, commands, RPCs and item uses, and open calls get an answer.
- **Client library:** cleans up when its resource stops.

## 1.0.2

- **Command permissions (RBAC):** a command with `ace = true` follows the groups in `server.cfg`: only players with `command.<name>` can use it. Staff groups need an `add_ace` line for each command.

## 1.0.1

- **Vehicles:** spawning and despawning a vehicle works without options. `warp` keeps trying for ten seconds, until the player sits in the vehicle.
- **Routing buckets:** calls accept an empty options table.
- **txAdmin:** announcements, restart warnings and shutdown messages show through the resource named in `fsx_presentation`.
- **Example configuration:** a police group.

## 1.0.0

First release.

- **Identity:** accounts, characters and slots, profiles, public numbers, licences, staff roles, bans.
- **Groups:** jobs, gangs and other group types, with grades, duty and a primary group per type.
- **Economy:** several account kinds, ledgered transfers and charges, payroll, group and joint accounts, invoices.
- **Inventory:** bags, stashes, ground drops, giving, unique items with metadata, weapons, item use.
- **Shop, status and vehicles:** versioned offers with stock; needs with decay; registered vehicles with keys, garages, trunks and gloveboxes.
- **Data stores:** character, account and world data for resources.
- **Lua SDK:** server and client libraries, commands, RPC, scheduled jobs, routing buckets, logging and localization.
- **Adapter:** ban, allowlist, Discord and duplicate-login gates, a connection queue, game-event limits, txAdmin events.
- **Operations:** online backups, verified restore, checksummed migrations, integrity checks, credential rotation, audited offline grants.
