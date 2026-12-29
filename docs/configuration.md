# Configuration

The core reads one TOML file, named with `--config`. [`packaging/fsx.example.toml`](../packaging/fsx.example.toml) is a complete example.

- Unknown keys, duplicate keys and out-of-range values are refused, with the line and the rule.
- Relative paths start at the folder that holds the file.
- The file may be up to 1 MiB.
- Changes take effect when the core restarts. Run `fsx-server check` first; it also shows what the next start will change in the world.
- Money amounts are strings in minor units: `"12550"` is 125.50 with two minor digits.
- IDs are 1–48 lowercase letters, digits, `.`, `_` or `-`, starting with a letter. Labels are 1–48 characters.

Definitions that are in use are protected. The core refuses to start if an item, group, grade, stash, account kind or merchant that still holds something is removed or changed in a way that would break it.

## General

| Key | Default | Description |
|---|---|---|
| `config_version` | required | `1` |
| `world` | required | World name: 1–63 lowercase letters, digits or `-` |
| `modules` | required | `identity` (always), `groups`, `economy`, `inventory`, `shop`, `status`, `vehicles` |
| `resource_policy` | none | File with the resource access approved by `resources sync` |
| `storage.path` | required | The database file, on local storage |
| `storage.reserve_mib` | required | Free disk space to keep, 64–1,048,576. Below it, changes are refused. |

`shop` needs `economy` and `inventory`.

## `[adapter]`

| Key | Default | Description |
|---|---|---|
| `listen` | required | Loopback `IP:port` |
| `credential_profile` | required | Folder name under `credentials/` |
| `wire_versions` | required | `["1.0"]` |
| `quick_calls` | `true` | Answer simple changes of money, items and stored data at once and save them right after. With `false`, scripts wait until each change is on disk. See [Quick calls](scripting.md#quick-calls). |
| `renew_credentials` | `true` | Renew the credentials after half of their 90 days. See [Credentials](operations.md#credentials). |
| `client_fields` | `[]` | Fields a player's client receives about its own character: `profile`, `job`, `groups`, `balance`, `accounts`, `status`, `session`, `inventory`, `licenses` |
| `ace_principals` | `true` | Give players the principals `fsx.group.<id>`, `fsx.group.<id>.<grade>`, `fsx.job.<id>` and `fsx.staff.<role>` |
| `ban_check` | `false` | Refuse banned accounts when they connect. Needs `moderation.read` in `[resources.fsx_core]`. |
| `ban_check_fail_open` | `false` | Admit players while the core cannot be reached |

## `[resources.<name>]`

One table for each FiveM resource that calls the core, by folder name. Anything not granted is denied.

| Key | Description |
|---|---|
| `requires` | Modules the resource needs |
| `grants` | Capabilities, listed below |
| `manage_groups` | Groups it may manage, with `groups.manage` |
| `offers` | Offers it may read or sell, with `shop.read` or `shop.buy` |
| `stashes` | Stashes it may open, with `inventory.transfer`; `"@<resource>"` means every stash that resource defines |
| `stash_limit` | Stashes it may define at runtime, with `stash.manage`: 1–4,096, default 64 |
| `data_read` | Data namespaces of other resources it may read |
| `budgets` | Limits on what it may create, listed below |

| Budget | Applies to | Without it |
|---|---|---|
| `pay_per_hour`, `pay_per_call` | `money.pay` and `money.pay_any`, in minor units | No limit |
| `grant_items_per_hour`, such as `{ water = 200 }` | `inventory.grant` and `inventory.grant_container` | Refused for items not listed |
| `vehicles_per_hour`, such as `{ "*" = 50, adder = 2 }` | `vehicle.register` and `vehicle.register_any`; `"*"` is one total for all models not listed | Refused for models not listed |

An hour is the last 60 minutes. A call past a budget is declined with `BUDGET_EXCEEDED`.

| Module | Capabilities (`*` durable) |
|---|---|
| `identity` | `operation.read`, `operation.resolve`, `profile.read`, `profile.lookup`, `character.select`, `character.events`, `character.create`\*, `character.delete`\*, `character.admin`\*, `data.read`, `data.write`\*, `data.read_any`, `data.write_any`, `data.read_shared`, `data.write_shared`\*, `data.read_account`, `data.write_account`\*, `session.read`, `session.write`\*, `moderation.read`, `moderation.ban`\*, `moderation.ban_any`\*, `licenses.read`, `licenses.issue`\*, `licenses.manage` |
| `groups` | `groups.read`, `groups.read_any`, `groups.duty`, `groups.primary`\*, `groups.manage`\*, `groups.manage_any`\* |
| `economy` | `money.read`, `money.transfer`\*, `money.move`\*, `money.pay`\*, `money.charge`\*, `money.pay_any`\*, `money.charge_any`\*, `money.read_any`, `money.manage_payroll`\*, `invoice.send`\*, `invoice.pay`\*, `invoice.send_any`\*, `accounts.manage`\*, `accounts.move`\* |
| `inventory` | `inventory.read`, `inventory.move`\*, `inventory.transfer`\*, `inventory.drop`\*, `inventory.give`\*, `inventory.use`\*, `inventory.grant`\*, `inventory.take`\*, `inventory.metadata`\*, `inventory.capacity`\*, `inventory.grant_container`\*, `inventory.take_container`\*, `inventory.read_container`, `stash.manage`\* |
| `shop` | `shop.read`, `shop.buy`\* |
| `status` | `status.read`, `status.adjust`\* |
| `vehicles` | `vehicle.read`, `vehicle.register`\*, `vehicle.store`\*, `vehicle.store_any`, `vehicle.update`\*, `vehicle.transfer`\*, `vehicle.keys`\*, `vehicle.plate`\*, `vehicle.deregister`\*, `vehicle.register_any`\*, `vehicle.transfer_any`\*, `vehicle.update_any` |

A resource with a durable capability must also have `operation.read` and `operation.resolve`.

Capabilities that end in `_any` or `_container` work without a player, on any character, group or vehicle. Give them only to resources you trust with that.

`fsx_core` needs its own table for some features:

```toml
[resources.fsx_core]
grants = ["moderation.read", "inventory.read", "session.write", "operation.read", "operation.resolve"]
```

`moderation.read` is for the ban check and for staff roles (`[staff.<role>]`), `inventory.read` for the client `inventory` field and for counting items without waiting, and `session.write` for saving players when txAdmin stops the server.

## Identity

| Key | Default | Description |
|---|---|---|
| `identity.character_slots` | `16` | Characters each player can have, 1–16. A character script can set a lower number itself. |
| `identity.profile.required` | `false` | Require a full profile to create a character |
| `identity.profile.min_age`, `max_age` | `18`, `100` | Age limits |
| `identity.numbers.<kind>.pattern` | none | A public number for each character, 8–16 characters: `#` a digit, `A` a capital letter. Up to 6 kinds, for example `citizen`, `phone`, `account`. |
| `identity.starter.items` | none | Items for a new character, for example `{ water = 2 }`. A unique item starts with empty metadata. |
| `identity.starter.money` | none | Money for a new character by account kind, within `economy.clearing_floor` |
| `staff.<role>.identifiers` | required | FiveM identifiers with this role, up to 32 |
| `staff.<role>.rank` | required | 1–100. Staff cannot ban an equal or higher rank. |
| `licenses.<id>.label` | required | License name; up to 32 licenses |
| `licenses.<id>.expiry_days` | never | 1–3,650 |
| `licenses.<id>.issuer_groups`, `issuer_min_grade` | none, `0` | Who may issue, suspend and revoke it |
| `moderation.token_match` | `true` | Also match bans by hardware token |

## Groups

| Key | Default | Description |
|---|---|---|
| `groups.<id>.label` | required | Name |
| `groups.<id>.type` | `job` | `job`, or a type defined below |
| `groups.<id>.manager_min_grade` | none | Lowest grade that may manage members. Without it no grade does. |
| `groups.<id>.default_duty` | `false` | Members start on duty (jobs only) |
| `groups.<id>.account` | `false` | Open a shared group account |
| `groups.<id>.account_min_grade` | `manager_min_grade` | Lowest grade that may view and withdraw. Required for an account without `manager_min_grade`. |
| `groups.<id>.grades."<n>"` | required | A label, or `{ label, salary, off_duty_pay }`. Grades start at `"0"` without gaps. |
| `groups.types.<type>.max_memberships` | `16` | Groups of this type a character may hold |
| `groups.types.<type>.primary` | `true` | Whether one group of the type can be the primary one |

## Economy

| Key | Default | Description |
|---|---|---|
| `economy.currency` | required | Three capital letters. Fixed once the world exists. |
| `economy.minor_digits` | required | 0–4 |
| `economy.clearing_floor` | no limit | The most new money the server can ever create, as a negative amount: `"-1000000"` stops at 10,000.00. `"0"` creates none. |
| `economy.default_account` | `bank` | The account used for payroll, purchases and invoices. Fixed after the first start. |
| `economy.accounts.<kind>` | one `bank` | Up to 6 kinds: `label`, `transferable`, `cash`, `allow_negative` with `floor` |
| `economy.payroll.interval_minutes` | `15` | 5–120 |
| `economy.payroll.off_duty_ratio` | `0` | Percent of the salary paid off duty |
| `economy.payroll.source` | `issuance` | `issuance` creates the money; `group` pays from the group account |
| `economy.joint_accounts.max_per_character` | `2` | 1–16 |
| `economy.joint_accounts.max_members` | `8` | 2–32 |

## Inventory

| Key | Default | Description |
|---|---|---|
| `inventory.default_bag.slot_limit` | required | 1–64 |
| `inventory.default_bag.mass_limit_g` | required | 1–1,000,000 grams |
| `items.<id>.label`, `mass_g`, `stack_limit` | required | Name, grams per unit, units per slot (1–100) |
| `items.<id>.unique` | `false` | Each unit has its own ID and metadata. Needs `stack_limit = 1`. |
| `items.<id>.weapon.hash` | none | `WEAPON_...` |
| `items.<id>.weapon.ammo_item`, `throwable` | none, `false` | Ammunition item; whether it is thrown |
| `items.<id>.use.consume` | `1` | Units used up, 0–100. Without a `use` table the item cannot be used. |
| `items.<id>.use.status` | none | Points per status, for example `{ thirst = 35 }` |
| `items.<id>.use.handler` | none | Resource that performs the use |
| `inventory.drops.slot_limit`, `mass_limit_g` | `20`, `100000` | Size of a ground drop. Without `[inventory.drops]`, dropping is off. |
| `inventory.drops.lifetime_minutes` | `30` | 0 keeps drops forever |
| `inventory.drops.clear_on_restart` | `true` | Remove drops at start |
| `stashes.<id>.label`, `slot_limit`, `mass_limit_g` | required | Name and size |
| `stashes.<id>.owner` | required | `shared`, or `character` for one per character |
| `stashes.<id>.group`, `min_grade`, `on_duty` | none | Who may open it |
| `stashes.<id>.position`, `radius` | none, `2` | Published to resources, which check the distance |

## Shop, status and vehicles

| Key | Default | Description |
|---|---|---|
| `merchants.<id>.slot_limit`, `mass_limit_g` | required | Size of the merchant's stock |
| `offers."<id>".version` | required | Raise it whenever you change an offer |
| `offers."<id>".merchant`, `item`, `unit_price`, `currency` | required | What is sold, and for how much |
| `offers."<id>".max_quantity` | required | 1–100 per purchase |
| `offers."<id>".access` | required | `remote` |
| `offers."<id>".group`, `min_grade`, `on_duty` | none | Who may buy |
| `status.<id>.label` | required | Name; up to 16 statuses |
| `status.<id>.max`, `start` | `100`, `max` | Points, 1–1,000 |
| `status.<id>.decay_per_hour` | required | Points lost per hour while the character plays. `10` empties 100 points in 10 hours |
| `vehicles.plate_pattern` | required | 8 characters: `#` a digit, `A` a capital letter |
| `vehicles.garages` | any | Allowed garage IDs; new vehicles go to the first |
| `vehicles.storage.<class>` | `default` required | `trunk_slots`, `trunk_mass_g`, `glovebox_slots`, `glovebox_mass_g` |
| `vehicles.out_on_restart` | `keep` | `keep`, `store` or `impound` vehicles left out |

The core keeps a status, lowers it and lets items change it with `use.status`. Showing it, and what happens when it is empty, is the work of a HUD script. Such a script reads the field `status` and changes values with `status.adjust`; see [Scripting](scripting.md#reading).

## `[limits]`

The defaults suit most servers. Change them only for a measured reason.

| Key | Default | Range | Description |
|---|---|---|---|
| `handshake_ms` | 5,000 | 100–30,000 | Time for the adapter to complete its handshake |
| `frame_ms` | 2,000 | 100–30,000 | Time to read or write one frame |
| `ping_ms` | 5,000 | 50–60,000 | Keep-alive interval |
| `idle_ms` | 15,000 | 100–120,000 | A silent link is closed after this time |
| `drain_ms` | 10,000 | 0–60,000 | Time to finish accepted work on a stop |
| `call_ms` | 2,000 | 100–60,000 | Default time budget of a call |
| `max_in_flight` | 256 | 1–4,096 | Calls running at once |
| `per_resource` | 64 | 1–1,024 | Calls running at once for one resource |
| `queue` | 1,024 | 1–65,536 | Executor queue |
| `pending_handshakes` | 16 | 1–64 | Unfinished handshakes at once |
| `hydration_ms` | 10,000 | 100–60,000 | Time to load a player |
| `per_actor` | 4 | 1–1,024 | Calls running at once for one player |
| `repair_ms` | 5,000 | 100–60,000 | Time to repair a view |
| `outbound_bytes` | 33,554,432 | 262,144–67,108,864 | Buffer for data waiting to be sent to the adapter |
| `waiting` | 512 | 0–4,096 | Calls that may wait for a free place |
| `actor_mutations_per_s` | 10 | 1–100,000 | Changes per player per second |
| `actor_mutation_burst` | 20 | 1–1,000,000 | Burst of the above |
| `resource_mutations_per_s` | 400 | 1–100,000 | Changes per resource per second |
| `resource_mutation_burst` | 800 | 1–1,000,000 | Burst of the above |
| `actor_reads_per_s` | 20 | 1–100,000 | Fresh reads per player per second |
| `actor_read_burst` | 40 | 1–1,000,000 | Burst of the above |
| `resource_reads_per_s` | 1,000 | 1–100,000 | Fresh reads per resource per second |
| `resource_read_burst` | 2,000 | 1–1,000,000 | Burst of the above |

## FXServer ConVars

`fsx_core` reads these when it starts. Use `set`, not `setr`, except for `fsx_locale`. Keep tokens and webhook URLs in a file that only the FXServer account can read.

| ConVar | Default | Description |
|---|---|---|
| `fsx_presentation` | `fsx_text` | Resource that shows text to players. With a `toast` export it also shows txAdmin's messages. |
| `fsx_locale` | `en` | Language of `FSX.locale`. Use `setr`. |
| `fsx_log_webhook_<category>` | none | Discord webhook for `money`, `moderation`, `items`, `vehicles` or `staff` |
| `fsx_gate_duplicate` | `0` | `1` refuses a second login of the same account |
| `fsx_allowlist`, `fsx_allowlist_licenses` | `0`, none | `1` admits only the listed licenses and players with the ACE `fsx.allowlist` |
| `fsx_closed`, `fsx_closed_message` | `0`, none | `1` starts closed to all but staff and the ACE `fsx.closed.bypass`. The commands `fsx_close` and `fsx_open` switch it. |
| `fsx_discord_guild`, `fsx_discord_roles`, `fsx_discord_token` | none | Require membership of a Discord server, and one of the roles |
| `fsx_discord_timeout_ms`, `fsx_discord_fail_open`, `fsx_discord_cache_s` | `4000`, `0`, `300` | Request timeout; admit players when Discord fails; cache time |
| `fsx_queue` | `0` | `1` queues players while the server is full |
| `fsx_queue_grace_s` | `120` | Seconds a dropped player's slot is kept |
| `fsx_queue_staff`, `fsx_queue_max` | `100`, `1000` | Staff priority; most players waiting. The ACE `fsx.queue.<n>` gives priority `n`. |
| `fsx_event_limits` | none | Per-player limits for game events: `explosionEvent=5/1` means a burst of 5 and 1 per second |
| `fsx_event_limits_log` | `moderation` | Log category for events over the limit |
