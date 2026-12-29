# Scripting

Resources use the core through the `FSX` table. Every function, with its parameters and results, is described in [`sdk.meta.lua`](../resources/fsx_core/server/sdk.meta.lua). Add that file to the workspace library of the Lua Language Server for completion and checks in your editor.

## A first resource

```lua
-- fxmanifest.lua
fx_version 'cerulean'
game 'gta5'
server_only 'yes'
dependency 'fsx_core'

server_script '@fsx_core/server/sdk.lua'
server_script 'server.lua'

fsx_requires { 'economy' }
fsx_grants { 'profile.read', 'money.read', 'money.transfer', 'operation.read', 'operation.resolve' }
```

```lua
-- server.lua
FSX.command('balance', function(ctx)
    local balance, err = FSX.player(ctx.actor, 'balance')
    ctx.reply(balance or ('Not available: ' .. err.code))
end)
```

Approve its access with `fsx-server resources sync`, or write a `[resources.<name>]` table in `fsx.toml` ([Configuration](configuration.md#resourcesname)). Then restart the core.

A resource with client scripts must leave out `dependency 'fsx_core'` and start after `fsx_core` in `server.cfg`.

### Manifest declarations

| Declaration | Meaning |
|---|---|
| `fsx_requires` | Modules the resource needs |
| `fsx_grants` | Capabilities it asks for |
| `fsx_manage_groups`, `fsx_offers`, `fsx_stashes`, `fsx_data_read` | Groups, offers, stashes and data namespaces it asks for |
| `fsx_budgets` | Budgets it asks for |
| `fsx_stash_limit` | How many stashes it may define at runtime, with `stash.manage`: 1–4,096, default 64 |

A declaration is a request. Only what the operator approves takes effect.

## Handles

| Function | Returns |
|---|---|
| `FSX.account(source)` | A handle for a player who is choosing a character |
| `FSX.actor(source)` | A handle for a player with a loaded character |
| `FSX.players(filter)` | Handles of the loaded players |
| `FSX.find(ref)` | The player with a character ID or public number |

Get the handle from the event's `source`, never from a value that a client sent. A handle stops working when the player leaves or changes character.

## Reading

```lua
local job, err = FSX.player(source, 'job')        -- from memory, within this call
local fresh = FSX.readFresh(actor, 'balance')     -- asks the core
```

Fields are `profile`, `job`, `groups`, `balance`, `accounts`, `inventory`, `status`, `session` and `licenses`. Each needs its read grant. Do not guard a payment with a local read; the core checks the balance itself.

`FSX.inventory.count`, `has` and `canCarry` also answer from memory when `fsx_core` holds `inventory.read` and `inventory` is in [`adapter.client_fields`](configuration.md#adapter). They then return without waiting, so a loop that calls them needs its own `Wait`.

## Durable calls

Functions that change stored state take an operation ID:

```lua
local id, err = FSX.operation.new(actor)
if not id then return end                          -- the core is not available

local receipt, err = FSX.money.transfer(actor,
    { toCharacterId = target, amount = '12550', reason = 'gift' }, id)

if receipt and receipt.status == 'committed' then
    -- done
elseif receipt then
    -- declined: receipt.reason says why; nothing changed
elseif err.code == 'OUTCOME_UNKNOWN' then
    receipt = FSX.operation.resolve(actor, id)     -- settle with the same ID
end
```

- Create one ID for each order and keep it until you have a receipt. To retry, use the **same** ID. A new ID is a new order.
- `FSX.operation.resolve` returns the receipt, or cancels an order that never ran.
- A resource with a durable grant needs `operation.read` and `operation.resolve`.

Functions that reach the core wait inside a coroutine. Elsewhere, pass a final callback `function(value, err)`. Command and RPC handlers already run in a coroutine.

Money amounts are strings in minor units. One call moves at most 100 units of an item.

## Quick calls

`fsx_core` answers simple changes at once and hands them to the core right after. Scripts call the same functions and get the same receipts, only sooner. With `quick_calls = false` in `[adapter]` they wait until the change is on disk. [Performance](performance.md) compares both modes.

| Call | Quick unless |
|---|---|
| `FSX.money.pay` | The resource has a pay budget, or `economy.clearing_floor` is set |
| `FSX.money.charge` | It names `toGroup` |
| `FSX.money.move` | |
| `FSX.inventory.grant` | |
| `FSX.inventory.take` | `expectedVersion` is not the version of the bag |
| `FSX.inventory.takeItem` | It has `metadata` |
| `FSX.inventory.setMetadata` | `expectedVersion` is not the version of the bag |
| `FSX.data.set` | `fsx_core` does not know the stored version yet, or `expectedVersion` is a different one |

This applies to calls without a callback, on the actor's own character. Item calls are quick when `fsx_core` [keeps the bags in memory](#reading). Everything else waits for the core as usual. So does a quick call that may be declined, for example with too little money or a full bag.

A quick receipt has no `sequence`, and a money receipt no `ledgerId`. `FSX.operation.get(actor, id)` waits for the core and returns the stored receipt with both.

**What a crash can lose.** If FXServer crashes or the machine loses power, changes answered in the last moments may not be saved, although the script received `committed`. A restart of the core or of `fsx_core` loses nothing. Set `quick_calls = false` if every `committed` must already be on disk.

## Errors

Every call returns `value` or `nil, err`, with `err.code`, `err.message`, `err.retry` and sometimes `err.retryAfterMs`.

| `retry` | Codes | What to do |
|---|---|---|
| `fix` | `INVALID_ARGUMENT`, `NOT_YIELDABLE`, `UNSUPPORTED` | Correct the call |
| `never` | `FORBIDDEN`, `ID_CONFLICT`, `NO_JOB`, `POLICY_DENIED` | Do not retry |
| `refresh` | `NOT_READY`, `STALE_SESSION`, `STALE_VIEW`, `STALE_CURSOR` | Get the handle or data again |
| `backoff` | `OVERLOADED`, `UNAVAILABLE`, `DEADLINE_EXCEEDED` | Nothing ran. Retry later with the same ID. |
| `resolve` | `OUTCOME_UNKNOWN`, `NO_RECEIPT` | Settle with `FSX.operation.resolve` |
| `operator` | `HISTORY_UNAVAILABLE`, `INTEGRITY_FAILURE`, `INCOMPATIBLE` | Stop, and tell the operator |

The reasons of a declined receipt are `SLOT_TAKEN`, `POLICY_DENIED`, `STATE_CHANGED`, `LIMIT_EXCEEDED`, `RECIPIENT_UNAVAILABLE`, `INSUFFICIENT_FUNDS`, `OFFER_CHANGED`, `OUT_OF_STOCK`, `NO_CAPACITY`, `CONTAINER_CLOSED` and `BUDGET_EXCEEDED`. A cancelled receipt has `CANCELLED`.

## Commands and RPC

```lua
FSX.command('fine', function(ctx)
    ctx.reply(('Fining player %d.'):format(ctx.args.target.source))
end, {
    ace = 'fsx.job.police',
    args = {
        { name = 'target', type = 'player', self = false },
        { name = 'amount', type = 'integer', min = 1, max = 5000 },
    },
})
```

Argument types are `integer`, `word`, `text`, `choice`, `player`, `item`, `weapon` and `coords`. Set `ace = true` to require `command.<name>`.

A command with `ace = true` follows the groups in `server.cfg`. Allow it for a group, or for a [staff role](configuration.md):

```cfg
add_ace group.admin command.announce allow
add_ace fsx.staff.moderator command.announce allow
```

Each command needs a name of its own. A name keeps its kind of permission until the server restarts.

```lua
-- server
FSX.rpc.register('garage:list', function(source, args)
    local actor = FSX.actor(source)
    if not actor then return nil, { code = 'NOT_READY', message = 'No character' } end
    return FSX.vehicles.list(actor, args.cursor)
end)

-- client
local page, err = FSX.rpc.call('garage:list', {})
```

RPC calls are limited to 64 KiB and rate-limited per player. Treat every argument as untrusted input.

## Events

```lua
local stop = FSX.on('player.changed', function(e)
    print(e.actor, table.concat(e.fields, ', '))
end, { fields = { 'job' } })
```

| Event | When |
|---|---|
| `player.loaded`, `player.closed` | A character is ready, or gone |
| `player.changed`, `player.resynced` | View fields changed, or the view was replaced |
| `character.created`, `character.deleted`, `character.data` | A character or its stored data changed |
| `world.data` | Shared data changed |
| `money.changed`, `money.payroll`, `invoice.changed` | Money moved, salary was paid, an invoice changed |
| `inventory.container` | A bag, stash, drop or vehicle container changed |
| `license.changed` | A license changed |
| `vehicle.changed`, `vehicle.spawned`, `vehicle.despawned` | A vehicle or its entity changed |
| `core.availability` | The link to the core went up or down |
| `observer.reset` | Events were dropped; read again what you watch |
| `server.shutdown` | txAdmin is stopping the server |

Events arrive after the commit and only for data the resource may read. Treat them as hints: read the current state before you act.

## Server functions

| Area | Functions |
|---|---|
| Players | `account`, `actor`, `accountRef`, `accountSlots`, `player`, `readFresh`, `players`, `playersNear`, `find`, `hasCapability` |
| `character` | `list`, `create`, `setProfile`, `select`, `logout`, `delete`, `lookup`, `rename`, `forceDelete`, `setSlots` |
| `operation` | `new`, `get`, `resolve`, `recent` |
| `groups` | `has`, `count`, `countType`, `catalog`, `members`, `assign`, `remove`, `setPrimary`, `setDuty`, `membersAny`, `assignAny`, `removeAny`, `setPrimaryAny` |
| `money` | `transfer`, `move`, `pay`, `charge`, `payAny`, `chargeAny`, `balanceAny`, `history`, `groupBalance`, `groupMove`, `setPayroll` |
| `accounts` | `create`, `list`, `get`, `history`, `addMember`, `removeMember`, `setRole`, `deposit`, `withdraw`, `transfer` |
| `invoice` | `create`, `pay`, `cancel`, `list`, `createAny`, `cancelAny` |
| `inventory` | `list`, `catalog`, `count`, `has`, `canCarry`, `move`, `transfer`, `give`, `drop`, `drops`, `use`, `onUse`, `requestUse`, `grant`, `take`, `takeItem`, `setMetadata`, `setBagLimit`, `grantTo`, `takeFrom`, `listContainer` |
| `stash` | `define`, `remove` |
| `shop`, `status` | `shop.offer`, `shop.purchase`, `status.adjust` |
| `vehicles` | `list`, `get`, `listByOwner`, `listOut`, `register`, `setStored`, `setProps`, `transfer`, `setKeys`, `setPlate`, `deregister`, `registerAny`, `transferAny`, `spawn`, `despawn`, `fromEntity`, `entityOf` |
| `data` | `get`, `set`, `getShared`, `listShared`, `setShared`, `getAccount`, `setAccount` |
| `session` | `save`, `setState` |
| `licenses` | `issue`, `suspend`, `revoke`, `list`, `check` |
| `moderation` | `ban`, `unban`, `bans`, `check`, `banAny` |
| `buckets` | `set`, `get`, `players`, `setEntity`, `lockdown` |
| Helpers | `command`, `commands.list`, `rpc.register`, `rpc.ask`, `on`, `notify`, `cron`, `log`, `locale`, `rateLimit`, `triggerClients` |

Functions ending in `Any`, and others that take no actor, act as the resource itself, for work that no player started. The character may be offline. Their operation ID comes from `FSX.operation.new(nil)`:

```lua
local id = FSX.operation.new(nil)
local receipt, err = FSX.money.payAny(
    { characterId = characterId, amount = '50000', reason = 'refund' }, id)
```

`grantTo`, `takeFrom` and `listContainer` work on stashes that the resource defined with `FSX.stash.define`, and with `vehicle.read` on the trunk and glovebox of any registered vehicle. `FSX.vehicles.setProps` with `nil` in place of the actor changes any vehicle.

## Client

```lua
client_script '@fsx_core/client/sdk.lua'
client_script '@fsx_core/client/lib.lua'    -- optional helpers
client_script 'client.lua'
```

| File | Provides |
|---|---|
| `client/sdk.lua` | `FSX.client.get`, `isLoaded` and `on`; `FSX.rpc.call` and `handle`; `FSX.locale` |
| `client/lib.lua` | Vehicle properties, asset loading, zones and points, nearest players and entities, raycast, animations, teleport, blips, markers |
| `shared/lib.lua` | Plain Lua helpers for both sides |

`FSX.client.get(field)` returns the player's own fields that the operator allows in `adapter.client_fields`. They are for display only.

## Examples

`resources/[fsx_examples]` holds a text display, a character selector, a job and a shop. Each manifest lists the configuration it needs.
