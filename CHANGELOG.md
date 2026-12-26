# Changelog

FSX Core follows [semantic versioning](https://semver.org).

## Unreleased

- **Character slots:** `identity.character_slots` sets how many characters each player can have, from 1 to 16. Without it the limit is 16 instead of 4, and a character script sets a lower one. `FSX.accountSlots` also tells whether the number was set for that player alone.
- **Answers and events:** delivered as soon as they arrive instead of on the server's next frame.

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
