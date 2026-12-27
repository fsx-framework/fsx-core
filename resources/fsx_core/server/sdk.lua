-- SPDX-License-Identifier: Apache-2.0
-- FSX server Lua SDK. Load it in a consumer resource with
--   server_script '@fsx_core/server/sdk.lua'
-- and declare `dependency 'fsx_core'`.
--
-- Local calls return at once. Async calls take a final callback
-- `function(value, err)`, delivered once on the game thread and never
-- inline, even when the adapter answers during the call; without one they
-- wait when called from a coroutine and otherwise return NOT_YIELDABLE
-- before sending anything. Every call returns `value, nil` or `nil, err`,
-- where err has code, message and retry. Once this resource stops, no
-- callback, event handler or command handler of it runs again.

FSX = FSX or {}
FSX.character = FSX.character or {}
FSX.operation = FSX.operation or {}
FSX.groups = FSX.groups or {}
FSX.money = FSX.money or {}
FSX.invoice = FSX.invoice or {}
FSX.inventory = FSX.inventory or {}
FSX.shop = FSX.shop or {}
FSX.status = FSX.status or {}
FSX.data = FSX.data or {}
FSX.session = FSX.session or {}
FSX.moderation = FSX.moderation or {}
FSX.vehicles = FSX.vehicles or {}
FSX.licenses = FSX.licenses or {}
FSX.accounts = FSX.accounts or {}
FSX.stash = FSX.stash or {}
FSX.buckets = FSX.buckets or {}
FSX.commands = FSX.commands or {}

local RESOURCE = GetCurrentResourceName()
local stopped = false

local function failure(code, message, retry)
    return { code = code, message = message, retry = retry }
end

-- ------------------------------------------------------------ fsx_core itself

--- Whether fsx_core can answer. It may stop and start again while this
--- resource runs.
local up, starts = true, 0
do
    local state = GetResourceState('fsx_core')
    up = state ~= 'missing' and state ~= 'stopped' and state ~= 'stopping'
end

local function away()
    return failure('UNAVAILABLE', 'fsx_core is not started', 'backoff')
end

--- What a local export answers while fsx_core is away, by its kind of
--- answer: a plain value or `{ value, err }`.
local PLAIN = {
    fsxAccount = true, fsxAccountRef = true, fsxAccountSlots = true, fsxAccountSlotsOwn = true,
    fsxActor = true, fsxSource = true, fsxStatus = true, fsxOff = true, fsxQuick = true,
    fsxInventoryNow = true, fsxOperationBlock = true, fsxQuickFlat = true, fsxQuickNow = true,
}
local PAIR = {
    fsxPlayer = true, fsxFind = true, fsxPlayers = true, fsxPlayersNear = true, fsxOperationNew = true,
    fsxHasCapability = true, fsxGroupsHas = true, fsxGroupsCount = true, fsxGroupsCountType = true,
    fsxGroupsCatalog = true, fsxVehiclesFromEntity = true, fsxVehiclesEntityOf = true,
}

--- Set while `async` sends: whether the call names an operation, so that
--- its outcome is unknown when no answer comes.
local sent = nil

--- The exports of fsx_core.
local core = setmetatable({}, { __index = function(self, name)
    local target = exports.fsx_core
    local plain, pair = PLAIN[name], PAIR[name]
    local function call(_, ...)
        if not up then
            if plain then return nil end
            if pair then return { nil, away() } end
        end
        if sent then
            for i = 1, select('#', ...) do
                local arg = select(i, ...)
                if type(arg) == 'string' and arg:sub(1, 3) == 'op.' then sent.operation = true end
            end
        end
        return target[name](target, ...)
    end
    rawset(self, name, call)
    return call
end })

--- Set below: drops the player fields kept from earlier reads.
local forget = function() end

--- What makes calls cheap: the handles known to be current as
--- `{ generation, characterId? }` by session, the first part of this script's
--- operation IDs with the key that stands for this script beside it, how many
--- it made and the newest one, and the core's currency once a receipt named it.
local live, block, key, made, newest, currency = {}, nil, nil, 0, nil, nil
--- Quick calls are off in the core's settings.
local quickOff = false

--- The handles of one session, or of all, are no longer current. A new link
--- to the core may also have other settings and another era.
local function ended(session)
    if session then
        live[session] = nil
    else
        live, block, key, newest, currency, quickOff = {}, nil, nil, nil, nil, false
    end
end
AddEventHandler('fsx_core:ended', ended)

--- The handle was current a moment ago. Returns what is known of it.
local function current(handle)
    local known = live[handle.sessionId]
    if not known or known.generation ~= handle.generation then
        known = { generation = handle.generation }
        live[handle.sessionId] = known
    end
    return known
end

--- Calls waiting for their answer -> what settles them. fsx_core takes the
--- answers with it when it stops.
local open = {}

AddEventHandler('onResourceStop', function(name)
    if name == RESOURCE then
        stopped = true
    elseif name == 'fsx_core' then
        up, starts = false, starts + 1
        forget()
        ended()
        local waiting = open
        open = {}
        for call, settle in pairs(waiting) do
            settle(nil, call.operation
                and failure('OUTCOME_UNKNOWN', 'fsx_core stopped before the answer', 'resolve')
                or failure('UNAVAILABLE', 'fsx_core stopped', 'backoff'))
        end
    end
end)

-- ------------------------------------------------------------ registration

--- A command waits at most this long for this resource's registration; the
--- adapter answers sooner, so this only covers an fsx_core that stopped.
local REGISTER_WAIT_MS = 6000

--- This resource's registration with the core: 'registered', 'pending',
--- 'denied', 'failed' or 'unavailable'; the adapter starts one if none is
--- under way. nil when fsx_core is not started or predates fsxRegister.
local function registration(callback)
    local ok, state = pcall(function()
        return core:fsxRegister(callback)
    end)
    return ok and state or nil
end

-- Register when this resource loads and whenever fsx_core starts, not at
-- the first call: a player's first command must not find the resource
-- unregistered (NOT_READY, or no account handle).
-- A restarted fsx_core also learns this resource's event handlers, RPCs
-- and suggestions again.
local reoffer
registration()

--- fsx_core is starting: its exports answer a moment after onResourceStart.
local function rejoin()
    starts = starts + 1
    local mine, wait = starts, 0
    CreateThread(function()
        repeat
            Wait(wait)
            wait = math.min(wait + 50, 1000)
            if stopped or mine ~= starts then return end
        until registration()
        up = true
        reoffer()
    end)
end

AddEventHandler('onResourceStart', function(name)
    if name == 'fsx_core' then
        rejoin()
    end
end)

--- In a coroutine: wait while this resource's registration is in flight,
--- bounded by the adapter and REGISTER_WAIT_MS. Returns the state it
--- settled in, or nil if it did not settle in time.
local function registered()
    local p = promise.new()
    local state = registration(function(settled) p:resolve(settled) end)
    if state ~= 'pending' then
        return state
    end
    SetTimeout(REGISTER_WAIT_MS, function() p:resolve(false) end)
    return Citizen.Await(p) or nil
end

--- Run an adapter export that takes a final callback, in callback or
--- coroutine form.
local function async(invoke, callback)
    if callback ~= nil then
        if type(callback) ~= 'function' then
            return nil, failure('INVALID_ARGUMENT', 'callback must be a function', 'fix')
        end
        if not up then
            SetTimeout(0, function()
                if not stopped then callback(nil, away()) end
            end)
            return nil, nil
        end
        local sending, done, call = true, false, {}
        local function deliver(value, err)
            open[call] = nil
            if done or stopped then
                return
            end
            done = true
            callback(value, err)
        end
        open[call], sent = deliver, call
        local refused = invoke(function(value, err)
            if sending then
                -- Never call the callback inline: an answer that arrives
                -- during the send waits for the next scheduler turn.
                SetTimeout(0, function() deliver(value, err) end)
            else
                deliver(value, err)
            end
        end)
        sending, sent = false, nil
        if refused then
            SetTimeout(0, function() deliver(nil, refused) end)
        end
        return nil, nil
    end
    if not coroutine.isyieldable() then
        return nil, failure('NOT_YIELDABLE', 'pass a callback or call from a coroutine', 'fix')
    end
    if not up then
        return nil, away()
    end
    local p, call = promise.new(), {}
    local function settle(value, err)
        open[call] = nil
        p:resolve({ value, err })
    end
    open[call], sent = settle, call
    local refused = invoke(settle)
    sent = nil
    if refused then
        open[call] = nil
        return nil, refused
    end
    local result = Citizen.Await(p)
    return result[1], result[2]
end

--- The fields a quick call sends as plain arguments, in order.
local MONEY, ITEMS = { 'kind', 'amount', 'reason' }, { 'itemId', 'quantity', 'reason' }
local FLAT = {
    ['money.pay'] = MONEY, ['money.charge'] = MONEY, ['money.move'] = { 'from', 'to', 'amount' },
    ['inventory.grant'] = ITEMS, ['inventory.takeItem'] = ITEMS,
    ['data.set'] = { 'key', 'value', 'expectedVersion' },
}
--- The methods fsxQuickNow answers.
local NOW = { ['money.pay'] = true, ['money.charge'] = true, ['data.set'] = true }

--- What the answer to a quick call leaves out: `answer` is a whole receipt
--- as JSON, or the new version, or true.
local function receiptOf(method, input, operationId, known, answer)
    if type(answer) == 'string' and answer:byte() == 123 then -- "{"
        local receipt = json.decode(answer)
        known.characterId = receipt.result.characterId or known.characterId
        currency = receipt.result.currency or currency
        return receipt
    end
    local result
    if method == 'data.set' then
        result = { version = answer }
    elseif method == 'inventory.grant' then
        result = { characterId = known.characterId, itemId = input.itemId, quantity = input.quantity, version = answer }
    elseif method == 'money.move' then
        result = { from = input.from, to = input.to, amount = input.amount, currency = currency }
    else
        result = { characterId = known.characterId, kind = input.kind, amount = input.amount, currency = currency }
    end
    return { operationId = operationId, status = 'committed', result = result }
end

--- Whether `input` is no more than its plain `fields`, and the character is
--- the actor's own.
local function plain(input, fields, known)
    if input[fields[1]] == nil or input[fields[2]] == nil or input[fields[3]] == nil then
        return false
    end
    for field, value in pairs(input) do
        if field ~= fields[1] and field ~= fields[2] and field ~= fields[3]
            and not (field == 'characterId' and value == known.characterId) then
            return false
        end
    end
    return true
end

--- A durable call answered at once: its receipt, nil when the core has to
--- answer, or false while quick calls are off.
local function quick(method, actor, input, operationId)
    if type(actor) ~= 'table' or type(actor.sessionId) ~= 'string' or type(input) ~= 'table' then
        return nil
    end
    local fields, known, answer = FLAT[method], live[actor.sessionId], nil
    if known and known.generation == actor.generation and plain(input, fields, known) then
        local a, b, c = input[fields[1]], input[fields[2]], input[fields[3]]
        local whole = currency == nil or known.characterId == nil
        answer = 0
        if key and operationId == newest and NOW[method] and not whole then
            answer = core:fsxQuickNow(key, method, actor.sessionId, made, a, b, c)
        end
        if answer == 0 then -- nothing ready there yet
            answer = core:fsxQuickFlat(method, not whole, actor.sessionId, actor.generation, operationId, a, b, c)
        end
    else
        answer = core:fsxQuick(method, actor, input, operationId)
        known = answer and current(actor)
    end
    return answer and receiptOf(method, input, operationId, known, answer) or answer
end

--- A durable call that fsx_core may answer at once (`[adapter] quick_calls`).
--- It answers only what the core is certain to accept; any other call, and
--- every one with a callback, goes to the core and waits.
local function durable(method, name, actor, input, operationId, callback)
    if callback == nil and up and not quickOff and coroutine.isyieldable() then
        local receipt = quick(method, actor, input, operationId)
        if receipt then
            return receipt, nil
        end
        quickOff = receipt == false
    end
    return async(function(cb) return core[name](core, actor, input, operationId, cb) end, callback)
end

--- A selecting-account handle for a player, or nil. Local. Needs
--- character.select: nil for any other resource.
function FSX.account(source)
    return core:fsxAccount(source)
end

--- The player's redacted account reference: `acct_` and 32 hex digits, the
--- same for the account every time it joins this world, never its license.
--- nil for a player not bound to the core. Local; no grant. Use it to key
--- per-account data a resource keeps itself.
function FSX.accountRef(source)
    return core:fsxAccountRef(source)
end

--- The account's character slots (1-16) as of this player's bind, or nil for
--- a player not bound. Local; no grant. A select screen shows this many
--- slots; a change applies from the next connection. The second value is
--- true when the number was set for this account alone, and false when it is
--- the one of everybody (`identity.character_slots`).
function FSX.accountSlots(source)
    return core:fsxAccountSlots(source), core:fsxAccountSlotsOwn(source)
end

--- A ready character handle for a player, or nil. Local.
function FSX.actor(source)
    local actor = core:fsxActor(source)
    if actor then
        current(actor)
    end
    return actor
end

--- What FSX.player answered, by source and by session. fsx_core changes
--- the ConVar `fsx_view_<source % 256>` when a field read since then is no
--- longer current; until then the same read needs no call.
local VIEWS, DEFAULT_VIEW = 256, ''
local MAX_KEPT = 4096
local bySource, bySession, keptCount = {}, {}, 0

local function keptOf(who)
    if type(who) == 'table' then
        local kept = bySession[who.sessionId]
        return kept and kept.generation == who.generation and kept or nil
    end
    return bySource[who]
end

local function copyOf(value)
    if type(value) ~= 'table' then
        return value
    end
    local out = {}
    for k, v in pairs(value) do
        out[k] = copyOf(v)
    end
    return out
end

local function forgetViews()
    bySource, bySession, keptCount = {}, {}, 0
end
forget = forgetViews

--- What is kept for `who`, new when the view changed since; nil without the
--- ConVar.
local function keeping(who, source)
    local convar = 'fsx_view_' .. source % VIEWS
    local version = GetConvarInt(convar, 0)
    if version == 0 then
        return nil
    end
    local kept = keptOf(who)
    if not kept or kept.version ~= version or kept.convar ~= convar then
        if not kept then
            if keptCount >= MAX_KEPT then
                forgetViews()
            end
            keptCount = keptCount + 1
        end
        kept = { convar = convar, version = version, fields = {}, bag = nil }
        if type(who) == 'table' then
            kept.generation = who.generation
            bySession[who.sessionId] = kept
        else
            bySource[who] = kept
        end
    end
    return kept
end

--- What is kept for `who` and still current, or nil.
local function currentOf(who)
    local kept = keptOf(who)
    return kept and up and GetConvarInt(kept.convar, 0) == kept.version and kept or nil
end

--- A copied field, or the default view, of a ready player. Local. Each
--- field needs its read grant: profile.read, groups.read (job),
--- money.read (balance, accounts), inventory.read or status.read;
--- NOT_READY while the view is being repaired. `accounts` is
--- `{ [kind] = 'minor' }`, signed decimal strings, with
--- `[economy.accounts]` configured.
function FSX.player(actorOrSource, field)
    local kept = currentOf(actorOrSource)
    if kept then
        local value = kept.fields[field or DEFAULT_VIEW]
        if value ~= nil then
            return copyOf(value), nil
        end
    end
    local result = core:fsxPlayer(actorOrSource, field)
    kept = result[3] ~= nil and keeping(actorOrSource, result[3])
    if kept then
        kept.fields[field or DEFAULT_VIEW] = copyOf(result[1])
    end
    return result[1], result[2]
end

--- The ready player `ref` names, as `{ source = n, actor = handle }`, or
--- nil when none is online. Local and advisory. `ref` is a server ID, `{
--- characterId = id }` or `{ kind = k?, value = v }` for a public number; the
--- last two need profile.lookup.
function FSX.find(ref)
    local result = core:fsxFind(ref)
    return result[1], result[2]
end

--- Ready players as `{ source, actor }` entries ordered by server ID: all,
--- or with `{ group, minGrade?, onDuty? }` a group's members (groups.read).
--- Local and advisory.
function FSX.players(filter)
    local result = core:fsxPlayers(filter)
    return result[1], result[2]
end

--- `{ x, y, z }` from a vector3 or a table, so it crosses into JS plainly.
local function point(c)
    local t = type(c)
    if t ~= 'table' and t ~= 'vector3' and t ~= 'vector4' then
        return c
    end
    return { x = c.x or c[1], y = c.y or c[2], z = c.z or c[3] }
end

--- Joined players whose ped is within `radius` metres of `coords`, in
--- routing bucket `bucket` when given, closest first, as `{ source,
--- distance, actor? }`. Local, from the server's ped positions under OneSync;
--- `actor` only for a ready player.
function FSX.playersNear(coords, radius, bucket)
    local result = core:fsxPlayersNear(point(coords), radius, bucket)
    return result[1], result[2]
end

--- An ordered read of one granted field after every earlier commit:
--- `{ value = ..., rev = string }`. Async. Never needed for a cached read.
function FSX.readFresh(actor, field, callback)
    return async(function(cb) return core:fsxReadFresh(actor, field, cb) end, callback)
end

function FSX.character.list(account, callback)
    return async(function(cb) return core:fsxCharacterList(account, cb) end, callback)
end

--- Durable: input { slot = 1..4, displayName?, profile? }. A profile has
--- firstName, lastName, birthDate, gender, nationality? and heightCm?;
--- displayName defaults to First Last when it fits. Mint one operation ID
--- and reuse it for every retry.
function FSX.character.create(account, input, operationId, callback)
    return async(function(cb) return core:fsxCharacterCreate(account, input, operationId, cb) end, callback)
end

--- Durable: complete a character's missing profile once.
function FSX.character.setProfile(account, input, operationId, callback)
    return async(function(cb) return core:fsxCharacterSetProfile(account, input, operationId, cb) end, callback)
end

--- Durable: soft-delete an unselected character owned by this account.
function FSX.character.delete(account, input, operationId, callback)
    return async(function(cb) return core:fsxCharacterDelete(account, input, operationId, cb) end, callback)
end

--- Resource-level active-character lookup by { kind, value } or { characterId }.
function FSX.character.lookup(input, callback)
    return async(function(cb) return core:fsxCharacterLookup(input, cb) end, callback)
end

--- Returns a ready actor handle once the character's view is installed.
function FSX.character.select(account, characterId, callback)
    return async(function(cb) return core:fsxCharacterSelect(account, characterId, cb) end, callback)
end

--- Returns a new selecting-account handle.
function FSX.character.logout(actor, callback)
    return async(function(cb) return core:fsxCharacterLogout(actor, cb) end, callback)
end

--- What this resource listens to, offered again when fsx_core restarts.
local listeners = {}

local function listen(entry)
    local result = core:fsxOn(entry.event, function(payload)
        if not stopped and listeners[entry] then
            entry.handler(payload)
        end
    end, entry.filter)
    if result.error then
        return result.error
    end
    entry.id = result.id
end

--- Register a local event handler: player.loaded,
--- player.resynced, player.changed, player.closed, core.availability,
--- observer.reset, inventory.container, vehicle.changed, vehicle.spawned,
--- vehicle.despawned, character.data, world.data, money.payroll,
--- invoice.changed or money.changed. `filter` may be `{ actor = handle }`
--- for player events and money.changed, and player.changed also takes
--- `fields = { 'job', ... }`, which must be granted; the other events take
--- no filter. inventory.container reaches a resource holding
--- inventory.read for every changed drop and vehicle part and every
--- changed stash it may open: `{ container = { kind, id, characterId?,
--- part? }, version, closed, position?, bucket? }`, position in metres for
--- a drop that just opened. vehicle.changed reaches a resource holding
--- vehicle.read: `{ vehicleId, version, stored, owner, ownerKind, plate,
--- minGrade?, deregistered? }` (ownerKind 'character' or 'group',
--- minGrade for a group owner, deregistered only as true); so do
--- vehicle.spawned `{ vehicleId, entity, netId, resource, respawned }` and
--- vehicle.despawned `{ vehicleId, entity, netId, reason, stored? }`
--- (reason `despawned` or `removed`). character.data
--- carries `{ characterId, namespace, key, version }` only (never the
--- value), after a committed write to an owned or allowlisted namespace.
--- world.data carries `{ namespace, key, version }` for a world namespace, to its owner and resources holding data.read_shared that
--- list it in data_read. money.payroll and invoice.changed reach every resource holding
--- money.read: `{ characterId, groupId, grade, amount, onDuty,
--- intervalStart, ledgerId }` for one payroll payment and `{ invoiceId,
--- status, fromCharacterId, toCharacterId, fromGroup? }` for an invoice
--- (one of a resource has fromResource and fromLabel, no fromCharacterId)
--- created, paid or cancelled; amounts and times are decimal strings.
--- money.changed reaches them too, once per posting to a wallet:
--- `{ ledgerId, kind, delta, balance, reason, counterpartyKind, actorId?,
--- characterId | groupId | accountId }`, delta and balance signed decimal
--- strings; with `{ actor = handle }` only postings whose characterId or
--- actorId is that actor's character, until the handle goes stale.
--- None authorizes a write: read again. Returns a dispose
--- function, which is idempotent, or nil and an error.
function FSX.on(event, handler, filter)
    if type(handler) ~= 'function' then
        return nil, failure('INVALID_ARGUMENT', 'handler must be a function', 'fix')
    end
    local entry = { event = event, handler = handler, filter = filter }
    if up then
        local problem = listen(entry)
        if problem then
            return nil, problem
        end
    end
    listeners[entry] = true
    return function()
        if listeners[entry] then
            listeners[entry] = nil
            if entry.id then core:fsxOff(entry.id) end
        end
    end
end

--- Mint an operation ID in the open era. Local. Returns `id, nil`, or
--- `nil, err` with UNAVAILABLE while the core link is down and
--- STALE_SESSION for a handle that is no longer current. Pass nil for a
--- resource-level write (FSX.data.setShared, FSX.groups.assignAny...).
function FSX.operation.new(actorOrAccount)
    local handle = type(actorOrAccount) == 'table' and actorOrAccount or nil
    if block and up and (actorOrAccount == nil
        or handle and live[handle.sessionId or ''] and live[handle.sessionId].generation == handle.generation) then
        made = made + 1
        newest = ('%s%012x'):format(block, made)
        return newest, nil
    end
    local result = core:fsxOperationNew(actorOrAccount)
    if result[1] then
        if handle then
            current(handle)
        end
        if not block then
            local mine = core:fsxOperationBlock()
            if mine then
                block, key, made = mine[1], mine[2], 0
            end
        end
    end
    return result[1], result[2]
end

--- (A nil actor reads this resource's own resource-level operations.)
function FSX.operation.get(actorOrAccount, operationId, callback)
    return async(function(cb) return core:fsxOperationGet(actorOrAccount, operationId, cb) end, callback)
end

--- Settle an uncertain operation by its original ID: returns the existing
--- receipt, or cancels an unseen ID so a late original has no effect.
function FSX.operation.resolve(actorOrAccount, operationId, callback)
    return async(function(cb) return core:fsxOperationResolve(actorOrAccount, operationId, cb) end, callback)
end

--- One page of this resource's receipts for the actor, newest first:
--- `{ items = {...}, nextCursor = string|nil }`. Pass nextCursor back for
--- the next page. Never infer an order from an amount or a timestamp.
function FSX.operation.recent(actorOrAccount, cursor, callback)
    return async(function(cb) return core:fsxOperationRecent(actorOrAccount, cursor, cb) end, callback)
end

--- Local: whether this resource holds capability `name` for an enabled
--- module. The core still checks every operation.
function FSX.hasCapability(name)
    local result = core:fsxHasCapability(name)
    return result[1], result[2]
end

--- Local and advisory: whether a ready actor holds `groupId` at
--- `minGrade` (default 0) or above. `false` is a successful answer. Needs
--- groups.read; NOT_READY while the view is repaired. Never authorizes.
function FSX.groups.has(actor, groupId, minGrade)
    local result = core:fsxGroupsHas(actor, groupId, minGrade)
    return result[1], result[2]
end

--- Local and advisory: ready members of `groupId`, or with `dutyOnly`
--- those on duty with it as their primary job. Covers ready players only;
--- 0 is a successful answer. Needs groups.read. Never authorizes.
function FSX.groups.count(groupId, dutyOnly)
    local result = core:fsxGroupsCount(groupId, dutyOnly)
    return result[1], result[2]
end

--- A page of a group's members, offline ones included: input { groupId,
--- cursor?, name? } (name: a case-insensitive search). The actor must manage
--- the group (POLICY_DENIED otherwise). Items are { characterId, displayName,
--- grade, online }, by character ID.
function FSX.groups.members(actor, input, callback)
    return async(function(cb) return core:fsxGroupsMembers(actor, input, cb) end, callback)
end

--- Resource-level: the same page for staff tools. Needs groups.read_any.
function FSX.groups.membersAny(input, callback)
    return async(function(cb) return core:fsxGroupsMembersAny(input, cb) end, callback)
end

--- Durable, resource-level staff change on any character, no manager
--- actor: input { targetId, groupId, grade, expectedGrade, reason }. Needs
--- groups.manage_any; the receipt is this resource's.
function FSX.groups.assignAny(input, operationId, callback)
    return async(function(cb) return core:fsxGroupsAssignAny(input, operationId, cb) end, callback)
end

--- Durable, resource-level: input { targetId, groupId, expectedGrade, reason }.
function FSX.groups.removeAny(input, operationId, callback)
    return async(function(cb) return core:fsxGroupsRemoveAny(input, operationId, cb) end, callback)
end

--- Durable, resource-level: input { targetId, groupId, reason }: the
--- target's primary of the group's type.
function FSX.groups.setPrimaryAny(input, operationId, callback)
    return async(function(cb) return core:fsxGroupsSetPrimaryAny(input, operationId, cb) end, callback)
end

--- Local: every configured group and type: `{ configDigest, types = { [type]
--- = { maxMemberships, primary } }, groups = { [groupId] = { label, type,
--- managerMinGrade, defaultDuty, account, accountMinGrade?, grades = { {
--- grade, label, salary, offDutyPay } } } } }`; managerMinGrade is nil for a
--- group no grade manages. Needs groups.read. Cached by the adapter when
--- this resource registered.
function FSX.groups.catalog()
    local result = core:fsxGroupsCatalog()
    return result[1], result[2]
end

--- Local and advisory: ready players holding a group of `type`, or with
--- `dutyOnly` those on duty in a job of that type, each counted once.
function FSX.groups.countType(type, dutyOnly)
    local result = core:fsxGroupsCountType(type, dutyOnly)
    return result[1], result[2]
end

--- Durable: input { targetId, groupId, grade, expectedGrade } where
--- expectedGrade is the target's current grade or 'absent'.
function FSX.groups.assign(actor, input, operationId, callback)
    return async(function(cb) return core:fsxGroupsAssign(actor, input, operationId, cb) end, callback)
end

--- Durable: input { targetId, groupId, expectedGrade }.
function FSX.groups.remove(actor, input, operationId, callback)
    return async(function(cb) return core:fsxGroupsRemove(actor, input, operationId, cb) end, callback)
end

--- Durable: input { groupId }, one of the actor's own memberships: the
--- primary of its type (the type `job` primary is the job).
function FSX.groups.setPrimary(actor, input, operationId, callback)
    return async(function(cb) return core:fsxGroupsSetPrimary(actor, input, operationId, cb) end, callback)
end

--- Session-only duty for the actor's primary group, guarded by the view
--- revision. On uncertainty, read duty and revision again before retrying.
function FSX.groups.setDuty(actor, enabled, expectedRev, callback)
    return async(function(cb) return core:fsxGroupsSetDuty(actor, enabled, expectedRev, cb) end, callback)
end

--- Durable: input { toCharacterId, amount, reason = 'gift', kind? }; amount is a decimal
--- string in minor units, kind a transferable account kind (default the
--- default kind).
function FSX.money.transfer(actor, input, operationId, callback)
    return async(function(cb) return core:fsxMoneyTransfer(actor, input, operationId, cb) end, callback)
end

--- Durable: input { from, to, amount }, two account kinds of the actor
--- (deposit and withdraw). Check in-person rules for a cash kind first.
function FSX.money.move(actor, input, operationId, callback)
    return durable('money.move', 'fsxMoneyMove', actor, input, operationId, callback)
end

--- Durable: input { characterId?, kind, amount, reason }: credits from
--- issuance, the actor by default. Declined BUDGET_EXCEEDED beyond the
--- limits of `[resources.<name>.budgets]`, if there are any.
function FSX.money.pay(actor, input, operationId, callback)
    return durable('money.pay', 'fsxMoneyPay', actor, input, operationId, callback)
end

--- Durable: input { characterId?, kind, amount, reason, toGroup? }: debits,
--- credited to a group account or the sink. Declined INSUFFICIENT_FUNDS.
function FSX.money.charge(actor, input, operationId, callback)
    return durable('money.charge', 'fsxMoneyCharge', actor, input, operationId, callback)
end

--- One page of the actor's ledger entries, newest first, of one `kind` or
--- all: `{ items = { { ledgerId, kind, amount, counterpartyKind, reason,
--- at } }, nextCursor = string|nil }`, amount signed and at in Unix ms,
--- both decimal strings.
function FSX.money.history(actor, kind, cursor, callback)
    return async(function(cb) return core:fsxMoneyHistory(actor, kind, cursor, cb) end, callback)
end

--- A group account: `{ groupId, balance, currency }`. Needs the actor at
--- the group's account_min_grade (otherwise POLICY_DENIED).
function FSX.money.groupBalance(actor, groupId, callback)
    return async(function(cb) return core:fsxMoneyGroupBalance(actor, groupId, cb) end, callback)
end

--- Durable: input { groupId, direction = 'deposit'|'withdraw', amount },
--- between the actor's default kind and the group account.
function FSX.money.groupMove(actor, input, operationId, callback)
    return async(function(cb) return core:fsxMoneyGroupMove(actor, input, operationId, cb) end, callback)
end

--- Durable, resource-level: input { characterId, paused, reason } pauses or
--- resumes a character's payroll. Needs money.manage_payroll; mint the ID
--- with FSX.operation.new(nil).
function FSX.money.setPayroll(input, operationId, callback)
    return async(function(cb) return core:fsxMoneySetPayroll(input, operationId, cb) end, callback)
end

--- Durable, resource-level: input { characterId | groupId,
--- kind?, amount, reason }: credits a character, online or not, or a group
--- account from issuance, under the same budget as FSX.money.pay. `kind` is
--- the default kind when absent; a group holds only that kind. Needs
--- money.pay_any; mint the ID with FSX.operation.new(nil). Async.
function FSX.money.payAny(input, operationId, callback)
    return async(function(cb) return core:fsxMoneyPayAny(input, operationId, cb) end, callback)
end

--- Durable, resource-level: input { characterId | groupId, kind?, amount,
--- reason, toGroup? }: debits a character, online or not, or a group
--- account, credited to `toGroup` or the sink. Declined INSUFFICIENT_FUNDS.
--- Needs money.charge_any. Async.
function FSX.money.chargeAny(input, operationId, callback)
    return async(function(cb) return core:fsxMoneyChargeAny(input, operationId, cb) end, callback)
end

--- Resource-level: input { characterId | groupId }: `{ characterId |
--- groupId, accounts = { [kind] = amount }, defaultAccount, currency }`,
--- amounts decimal strings. Needs money.read_any. Async.
function FSX.money.balanceAny(input, callback)
    return async(function(cb) return core:fsxMoneyBalanceAny(input, cb) end, callback)
end

--- Durable: input { toCharacterId, amount, reason, fromGroup? }. The result
--- has invoiceId and status 'open'. Its invoice.changed notice reaches the
--- handlers before the callback.
function FSX.invoice.create(actor, input, operationId, callback)
    return async(function(cb) return core:fsxInvoiceCreate(actor, input, operationId, cb) end, callback)
end

--- Durable: input { invoiceId }: pays it from the actor's default kind. A
--- closed invoice is declined STATE_CHANGED.
function FSX.invoice.pay(actor, input, operationId, callback)
    return async(function(cb) return core:fsxInvoicePay(actor, input, operationId, cb) end, callback)
end

--- Durable: input { invoiceId }, an open invoice the actor sent.
function FSX.invoice.cancel(actor, input, operationId, callback)
    return async(function(cb) return core:fsxInvoiceCancel(actor, input, operationId, cb) end, callback)
end

--- One page of the actor's invoices, `role` 'received' or 'sent':
--- `{ items = { { invoiceId, fromCharacterId, toCharacterId, amount,
--- currency, reason, status, createdAt, fromGroup?, closedAt? } },
--- nextCursor = string|nil }`.
function FSX.invoice.list(actor, role, cursor, callback)
    return async(function(cb) return core:fsxInvoiceList(actor, role, cursor, cb) end, callback)
end

--- Durable, resource-level: an invoice this resource issues itself {
--- toCharacterId, amount, reason, fromLabel, toGroup? }: rent, a scripted
--- fine. `fromLabel` (1-64 characters) is what the player sees; paying it
--- moves money from the recipient's default kind into the `toGroup` account
--- or, without one, the sink. Needs invoice.send_any; the receipt is this
--- resource's (FSX.operation.new(nil)). Async.
function FSX.invoice.createAny(input, operationId, callback)
    return async(function(cb) return core:fsxInvoiceCreateAny(input, operationId, cb) end, callback)
end

--- Durable, resource-level: cancel an open invoice this resource issued
--- { invoiceId }; any other looks missing. Needs invoice.send_any. Async.
function FSX.invoice.cancelAny(input, operationId, callback)
    return async(function(cb) return core:fsxInvoiceCancelAny(input, operationId, cb) end, callback)
end

--- One page of a container in slot order: the actor's bag, or with
--- `container` `{ kind = 'stash', id = ... }`, `{ kind = 'drop', id = ... }`
--- or `{ kind = 'vehicle', id = vehicleId, part = 'trunk' | 'glovebox' }`
--- a stash this resource may open, a drop or a part of a vehicle the actor
--- owns or holds a key to. Pass `nil` as the callback to wait in a
--- coroutine. `{ kind, label = string|nil, version = string, slotLimit,
--- massLimitG, closed, items = {...}, nextCursor = string|nil }`; a unique
--- stack also has instanceId and metadata. A per-character stash or vehicle
--- part not created yet is empty at version '0'.
function FSX.inventory.list(actor, cursor, callback, container)
    return async(function(cb) return core:fsxInventoryList(actor, cursor, cb, container) end, callback)
end

--- Durable: input { fromSlot, toSlot, itemId, quantity, expectedVersion,
--- instanceId? }; instanceId names a unique stack.
function FSX.inventory.move(actor, input, operationId, callback)
    return async(function(cb) return core:fsxInventoryMove(actor, input, operationId, cb) end, callback)
end

--- Durable: one stack between the actor's bag and a stash, drop or vehicle
--- part, or inside one of them: input { from, fromSlot, to, toSlot,
--- itemId, quantity, fromVersion, toVersion, instanceId? }, `from` and `to`
--- container references and each version as last listed ('0' for a
--- per-character stash or vehicle part not created yet). Check reach from
--- server-side positions first.
function FSX.inventory.transfer(actor, input, operationId, callback)
    return async(function(cb) return core:fsxInventoryTransfer(actor, input, operationId, cb) end, callback)
end

--- Durable: a new drop from the actor's bag: input { fromSlot, itemId,
--- quantity, expectedVersion, position = { x, y, z }, bucket, instanceId? }, position as
--- numbers of metres within 20000 (rounded to the centimetre) from the
--- server-side entity, bucket its routing bucket.
function FSX.inventory.drop(actor, input, operationId, callback)
    return async(function(cb) return core:fsxInventoryDrop(actor, input, operationId, cb) end, callback)
end

--- Durable: items from the actor's bag to another character selected in a
--- live session: input { toCharacterId, fromSlot, itemId, quantity,
--- expectedVersion, instanceId? }. Check the distance from server-side
--- positions first.
function FSX.inventory.give(actor, input, operationId, callback)
    return async(function(cb) return core:fsxInventoryGive(actor, input, operationId, cb) end, callback)
end

--- Resource-level: one page of open drops by ID: `{ items = { { id,
--- position = { x, y, z }, bucket, version, usedSlots, massG, expiresAt },
--- ... }, nextCursor = string|nil }`, position in metres.
function FSX.inventory.drops(cursor, callback)
    return async(function(cb) return core:fsxInventoryDrops(cursor, cb) end, callback)
end

--- Resource-level: the item and stash definitions and the drop settings
--- in one value, every page read: `{ configDigest, drops, items, stashes }`.
function FSX.inventory.catalog(callback)
    return async(function(cb) return core:fsxInventoryCatalog(cb) end, callback)
end

--- Durable: input { slot, itemId, expectedVersion, instanceId? }. Uses the item in that
--- slot of the actor's bag: removes its `consume` units and applies its
--- status changes together. Play any interruptible animation first and
--- call this only when it completes.
function FSX.inventory.use(actor, input, operationId, callback)
    return async(function(cb) return core:fsxInventoryUse(actor, input, operationId, cb) end, callback)
end

--- A question about the actor's bag that fsx_core can answer at once, or
--- nil: then it is asked the normal way.
local function inBag(question, actor, itemId, quantity, callback)
    if callback ~= nil or not coroutine.isyieldable() then
        return nil
    end
    return core:fsxInventoryNow(actor, question, itemId, quantity)
end

--- Units of `itemId` in the actor's bag, kept until the view changes, or nil
--- as `inBag`.
local function counted(actor, itemId, callback)
    if callback ~= nil or type(actor) ~= 'table' or type(itemId) ~= 'string' or not coroutine.isyieldable() then
        return nil
    end
    local kept = currentOf(actor)
    if not (kept and kept.bag) then
        local answer = core:fsxInventoryNow(actor, 'bag', itemId)
        kept = answer and keeping(actor, answer[1])
        if not kept then
            return nil
        end
        kept.bag = json.decode(answer[2])
    end
    if kept.bag[itemId] == nil then
        -- None, or no name of an item: fsx_core tells them apart, once.
        kept.bag[itemId] = core:fsxInventoryNow(actor, 'count', itemId)
    end
    return kept.bag[itemId]
end

--- Units of `itemId` in the actor's bag across every slot. Needs
--- inventory.read; reads the adapter's tracked bag when it is current.
--- Async.
function FSX.inventory.count(actor, itemId, callback)
    local now = counted(actor, itemId, callback)
    if now ~= nil then
        return now, nil
    end
    return async(function(cb) return core:fsxInventoryCount(actor, itemId, cb) end, callback)
end

--- Optional `quantity` (default 1) before the callback: `has(actor, id, cb)`
--- also works.
local function quantityAndCallback(quantity, callback)
    if type(quantity) == 'function' and callback == nil then
        return nil, quantity
    end
    return quantity, callback
end

--- Whether the actor's bag holds at least `quantity` (default 1) of
--- `itemId`, across slots. Needs inventory.read. Async.
function FSX.inventory.has(actor, itemId, quantity, callback)
    quantity, callback = quantityAndCallback(quantity, callback)
    local units = math.type(quantity or 1) == 'integer' and (quantity or 1) > 0 and counted(actor, itemId, callback)
    if units then
        return units >= (quantity or 1), nil
    end
    return async(function(cb) return core:fsxInventoryHas(actor, itemId, quantity, cb) end, callback)
end

--- Whether `quantity` (default 1) of `itemId` fits in the actor's bag now,
--- by mass, stack room and free slots, as the core places a grant. Advice
--- only: the core decides at the write. Needs inventory.read. Async.
function FSX.inventory.canCarry(actor, itemId, quantity, callback)
    quantity, callback = quantityAndCallback(quantity, callback)
    local now = inBag('canCarry', actor, itemId, quantity, callback)
    if now ~= nil then
        return now, nil
    end
    return async(function(cb) return core:fsxInventoryCanCarry(actor, itemId, quantity, cb) end, callback)
end

--- The inventory screen asks for a use: input { slot, itemId, instanceId? }.
--- Needs inventory.use and inventory.read. With a handler in the catalog, its
--- resource's FSX.inventory.onUse function runs and the answer is `{
--- dispatched = true, result = <its reply> }`; without one it is `{
--- dispatched = false }`: call FSX.inventory.use as before.
function FSX.inventory.requestUse(actor, input, callback)
    return async(function(cb) return core:fsxInventoryRequestUse(actor, input, cb) end, callback)
end

--- Durable: issue items into a bag: input { characterId?, itemId, quantity,
--- metadata?, reason }, under this resource's `grant_items_per_hour` budget
--- for the item (declined BUDGET_EXCEEDED past it, NO_CAPACITY when it does
--- not fit). metadata is for unique items only. A unique result also has
--- instanceIds and metadata.
function FSX.inventory.grant(actor, input, operationId, callback)
    return durable('inventory.grant', 'fsxInventoryGrant', actor, input, operationId, callback)
end

--- Durable: remove items from a bag slot: input { characterId?, slot,
--- itemId, quantity, expectedVersion, reason, instanceId? }.
function FSX.inventory.take(actor, input, operationId, callback)
    return async(function(cb) return core:fsxInventoryTake(actor, input, operationId, cb) end, callback)
end

--- Durable: remove `quantity` units of one item across the bag's slots in
--- slot order: input { characterId?, itemId, quantity, metadata?, reason };
--- metadata (unique items) matches instances holding every key. Declined
--- OUT_OF_STOCK, RECIPIENT_UNAVAILABLE or LIMIT_EXCEEDED (more than 16
--- instances). Needs inventory.take.
function FSX.inventory.takeItem(actor, input, operationId, callback)
    return durable('inventory.takeItem', 'fsxInventoryTakeItem', actor, input, operationId, callback)
end

--- Durable, resource-level: input { container, itemId,
--- quantity, metadata?, reason }: items into `container`, a stash this
--- resource defined `{ kind = 'stash', id }` or a vehicle's
--- `{ kind = 'vehicle', id, part = 'trunk' | 'glovebox' }` (which also needs
--- vehicle.read), under the `grant_items_per_hour` budget of
--- FSX.inventory.grant. Declined BUDGET_EXCEEDED or NO_CAPACITY. Needs
--- inventory.grant_container; mint the ID with FSX.operation.new(nil). Async.
function FSX.inventory.grantTo(input, operationId, callback)
    return async(function(cb) return core:fsxInventoryGrantTo(input, operationId, cb) end, callback)
end

--- Durable, resource-level: input { container, itemId, quantity, slot?,
--- metadata?, reason }: items out of such a container, across its slots in
--- slot order or from `slot` only; metadata as for FSX.inventory.takeItem.
--- Declined OUT_OF_STOCK or LIMIT_EXCEEDED. Needs inventory.take_container.
--- Async.
function FSX.inventory.takeFrom(input, operationId, callback)
    return async(function(cb) return core:fsxInventoryTakeFrom(input, operationId, cb) end, callback)
end

--- Resource-level: one page of such a container, as FSX.inventory.list
--- answers it. Needs inventory.read_container. Async.
function FSX.inventory.listContainer(container, cursor, callback)
    return async(function(cb) return core:fsxInventoryListContainer(container, cursor, cb) end, callback)
end

--- Durable: a bag's limits: input { characterId?, slotLimit, massLimitG }.
--- Declined LIMIT_EXCEEDED below its contents. Needs inventory.capacity.
function FSX.inventory.setBagLimit(actor, input, operationId, callback)
    return async(function(cb) return core:fsxInventorySetBagLimit(actor, input, operationId, cb) end, callback)
end

--- Durable: replace a unique instance's metadata: input { characterId?,
--- slot, instanceId, metadata, expectedVersion }. metadata is an object of
--- at most 1 KiB, keys of a-z 0-9 _, nested at most 2 deep.
function FSX.inventory.setMetadata(actor, input, operationId, callback)
    return async(function(cb) return core:fsxInventorySetMetadata(actor, input, operationId, cb) end, callback)
end

--- Durable: input { statusId, delta, reason }. `delta` is a nonzero
--- integer of thousandths of a point, at most the status's full range
--- either way; the value is clamped. `reason` is 1-48 of a-z 0-9 . _ -.
function FSX.status.adjust(actor, input, operationId, callback)
    return async(function(cb) return core:fsxStatusAdjust(actor, input, operationId, cb) end, callback)
end

--- One paged read of character data. input may include characterId,
--- namespace, keys and cursor; values are copied JSON objects or arrays.
function FSX.data.get(actor, input, callback)
    return async(function(cb) return core:fsxDataGet(actor, input, cb) end, callback)
end

--- Durable compare-and-set in this resource's namespace. value=nil deletes.
function FSX.data.set(actor, input, operationId, callback)
    return durable('data.set', 'fsxDataSet', actor, input, operationId, callback)
end

--- Resource-level: input { keys (1-32), namespace?, cursor? } from a world
--- namespace, this resource's by default (another needs data_read). `{
--- namespace, items = { { key, value, version } }, nextCursor? }`; keys that
--- are absent are left out. Needs data.read_shared.
function FSX.data.getShared(input, callback)
    return async(function(cb) return core:fsxDataGetShared(input, cb) end, callback)
end

--- Resource-level: input { namespace?, prefix?, cursor? }: a page of 64
--- keys in key order, `{ key, version, size }` each. Needs data.read_shared.
function FSX.data.listShared(input, callback)
    return async(function(cb) return core:fsxDataListShared(input, cb) end, callback)
end

--- Durable, resource-level: input { key, value, expectedVersion } ("0" for
--- a new key) in this resource's own world namespace; value=nil deletes.
--- The receipt is this resource's: mint the ID with FSX.operation.new(nil)
--- and settle it with FSX.operation.resolve(nil, id). Needs
--- data.write_shared. The resource decides which player may write.
function FSX.data.setShared(input, operationId, callback)
    return async(function(cb) return core:fsxDataSetShared(input, operationId, cb) end, callback)
end

--- One page of this resource's namespace of the player's account {
--- namespace?, keys?, cursor? }, for a selecting account or a ready actor.
--- Needs data.read_account; another namespace needs data_read.
function FSX.data.getAccount(actorOrAccount, input, callback)
    return async(function(cb) return core:fsxDataGetAccount(actorOrAccount, input, cb) end, callback)
end

--- Durable compare-and-set { key, value, expectedVersion } in this
--- resource's namespace of the player's account; value=nil deletes. Needs
--- data.write_account. For VIP flags and settings shared by every
--- character of the account.
function FSX.data.setAccount(actorOrAccount, input, operationId, callback)
    return async(function(cb) return core:fsxDataSetAccount(actorOrAccount, input, operationId, cb) end, callback)
end

--- Unreceipted checkpoint of one or more session fields (position is metres).
function FSX.session.save(actor, input, callback)
    return async(function(cb) return core:fsxSessionSave(actor, input, cb) end, callback)
end

--- Durable death/last-stand state change.
function FSX.session.setState(actor, input, operationId, callback)
    return async(function(cb) return core:fsxSessionSetState(actor, input, operationId, cb) end, callback)
end

--- Durable account ban or unban.
function FSX.moderation.ban(actor, input, operationId, callback)
    return async(function(cb) return core:fsxModerationBan(actor, input, operationId, cb) end, callback)
end
function FSX.moderation.unban(actor, input, operationId, callback)
    return async(function(cb) return core:fsxModerationUnban(actor, input, operationId, cb) end, callback)
end

--- One page of bans (active=true/false filters; nil returns all).
function FSX.moderation.bans(actor, input, callback)
    return async(function(cb) return core:fsxModerationBans(actor, input, cb) end, callback)
end

--- Resource-level connection check for trusted adapter use only.
function FSX.moderation.check(input, callback)
    return async(function(cb) return core:fsxModerationCheck(input, cb) end, callback)
end

--- Durable, resource-level ban without a staff actor, for an anti-cheat. `target` is a player source,
--- a handle, or `{ characterId }`, `{ accountId }` or `{ sessionId }`;
--- input { reason, durationMinutes (0 permanent), evidence }. The
--- receipt's result is `{ banId, until, accountRef }`, and once it commits
--- every joined player of that account is dropped with the ban's text. A
--- staff account is refused (FORBIDDEN). The receipt is this resource's:
--- mint the ID with FSX.operation.new(nil).
function FSX.moderation.banAny(target, input, operationId, callback)
    return async(function(cb) return core:fsxModerationBanAny(target, input, operationId, cb) end, callback)
end

-- ------------------------------------------------------------ licences

--- Durable: issue or renew a licence { characterId, licenseId, reason }.
--- With an actor, it acts for that player, who must hold one of the
--- licence's issuer groups at its grade (else declined POLICY_DENIED);
--- with nil it is this resource's own call and needs licenses.manage.
--- Both need licenses.issue. The licence is active from now and expires
--- after its configured days.
function FSX.licenses.issue(actor, input, operationId, callback)
    return async(function(cb) return core:fsxLicensesIssue(actor, input, operationId, cb) end, callback)
end

--- Durable: hold a licence until `until` (Unix ms, a number or decimal
--- string, at most a year ahead) { characterId, licenseId, until, reason }.
--- Issuing it again lifts the suspension.
function FSX.licenses.suspend(actor, input, operationId, callback)
    return async(function(cb) return core:fsxLicensesSuspend(actor, input, operationId, cb) end, callback)
end

--- Durable: revoke a licence { characterId, licenseId, reason }.
function FSX.licenses.revoke(actor, input, operationId, callback)
    return async(function(cb) return core:fsxLicensesRevoke(actor, input, operationId, cb) end, callback)
end

--- Resource-level: a character's configured licences { characterId },
--- each with what it is now (`effective`) and whether it is `valid`.
--- Needs licenses.read.
function FSX.licenses.list(input, callback)
    return async(function(cb) return core:fsxLicensesList(input, cb) end, callback)
end

--- Resource-level police check by { characterId } or a public number
--- { kind, value }, optionally one `licenseId`: `{ characterId,
--- displayName, licenses = { [id] = { label, status, valid, expiresAt,
--- suspendedUntil } } }`. Needs licenses.read.
function FSX.licenses.check(input, callback)
    return async(function(cb) return core:fsxLicensesCheck(input, cb) end, callback)
end

-- ------------------------------------------------------------ character admin

--- Durable, resource-level staff rename { characterId, displayName,
--- firstName?, lastName?, reason } (names only for a character with a
--- profile). A selected character is declined STATE_CHANGED. Needs
--- character.admin; the receipt is this resource's.
function FSX.character.rename(input, operationId, callback)
    return async(function(cb) return core:fsxCharacterRename(input, operationId, cb) end, callback)
end

--- Durable, resource-level: hide a character for good { characterId,
--- reason }; its money, items and ledgers stay. Needs character.admin.
function FSX.character.forceDelete(input, operationId, callback)
    return async(function(cb) return core:fsxCharacterForceDelete(input, operationId, cb) end, callback)
end

--- Durable, resource-level: the character slots of a character's account
--- { characterId, slots (1-16), reason }. Needs character.admin.
function FSX.character.setSlots(input, operationId, callback)
    return async(function(cb) return core:fsxCharacterSetSlots(input, operationId, cb) end, callback)
end

--- One page of the actor's owned and keyed vehicles: `{ items = {...},
--- nextCursor = string|nil }`. Pass nextCursor back for the next page.
function FSX.vehicles.list(actor, cursor, callback)
    return async(function(cb) return core:fsxVehiclesList(actor, cursor, cb) end, callback)
end

--- Resource-level: one vehicle by input { vehicleId } or { plate }.
function FSX.vehicles.get(input, callback)
    return async(function(cb) return core:fsxVehiclesGet(input, cb) end, callback)
end

--- Durable: a new vehicle: input { characterId? | groupId, minGrade?,
--- model, props?, class?, stored? } under this resource's
--- `vehicles_per_hour` budget for the model or `*`. The result has vehicleId,
--- plate, vin, model, owner, ownerKind, class, stored and version.
function FSX.vehicles.register(actor, input, operationId, callback)
    return async(function(cb) return core:fsxVehiclesRegister(actor, input, operationId, cb) end, callback)
end

--- Durable: input { vehicleId, stored, expectedVersion }, stored
--- 'garage:<id>', 'impound' or 'out'. Owner or key holder only, unless
--- this resource holds vehicle.store_any. With a nil actor it is
--- resource-level (needs vehicle.store_any; mint the ID with
--- FSX.operation.new(nil)).
function FSX.vehicles.setStored(actor, input, operationId, callback)
    return async(function(cb) return core:fsxVehiclesSetStored(actor, input, operationId, cb) end, callback)
end

--- Durable: input { vehicleId, props, expectedVersion }; props is an object
--- of at most 4 KiB of JSON. With a nil actor it is resource-level (needs
--- vehicle.update_any too; mint the ID with FSX.operation.new(nil)).
function FSX.vehicles.setProps(actor, input, operationId, callback)
    return async(function(cb) return core:fsxVehiclesSetProps(actor, input, operationId, cb) end, callback)
end

--- Durable, owner only: input { vehicleId, toCharacterId | toGroupId,
--- minGrade?, expectedVersion }. Clears the keys.
function FSX.vehicles.transfer(actor, input, operationId, callback)
    return async(function(cb) return core:fsxVehiclesTransfer(actor, input, operationId, cb) end, callback)
end

--- Durable, owner only: input { vehicleId, keys = { characterId, ... },
--- expectedVersion }, at most 8 key holders.
function FSX.vehicles.setKeys(actor, input, operationId, callback)
    return async(function(cb) return core:fsxVehiclesSetKeys(actor, input, operationId, cb) end, callback)
end

--- Durable, resource-level: input { vehicleId, plate, expectedVersion }.
--- Needs vehicle.plate; mint the ID with FSX.operation.new(nil).
function FSX.vehicles.setPlate(input, operationId, callback)
    return async(function(cb) return core:fsxVehiclesSetPlate(input, operationId, cb) end, callback)
end

--- Durable, resource-level: input { characterId | groupId,
--- minGrade?, model, plate?, props?, class?, stored? }: a new vehicle for
--- any character or group, with the plate wanted (declined SLOT_TAKEN when
--- another vehicle has it) or one from the pattern. Needs
--- vehicle.register_any and a `vehicles_per_hour` entry for the model or
--- `*`. The result is as for FSX.vehicles.register. Async.
function FSX.vehicles.registerAny(input, operationId, callback)
    return async(function(cb) return core:fsxVehiclesRegisterAny(input, operationId, cb) end, callback)
end

--- Durable, resource-level: input { vehicleId, toCharacterId | toGroupId,
--- minGrade?, expectedVersion, reason }: any vehicle, whoever owns it.
--- Clears the keys. Needs vehicle.transfer_any. Async.
function FSX.vehicles.transferAny(input, operationId, callback)
    return async(function(cb) return core:fsxVehiclesTransferAny(input, operationId, cb) end, callback)
end

--- Durable, resource-level: input { vehicleId, expectedVersion }. Needs
--- vehicle.deregister.
function FSX.vehicles.deregister(input, operationId, callback)
    return async(function(cb) return core:fsxVehiclesDeregister(input, operationId, cb) end, callback)
end

--- Resource-level: one page of 8 vehicles of input { characterId } or
--- { groupId }, with cursor?: `{ items, nextCursor? }`. Needs vehicle.read.
function FSX.vehicles.listByOwner(input, callback)
    return async(function(cb) return core:fsxVehiclesListByOwner(input, cb) end, callback)
end

--- Resource-level: one page of 8 vehicles that are out. Needs vehicle.read.
function FSX.vehicles.listOut(cursor, callback)
    return async(function(cb) return core:fsxVehiclesListOut(cursor, cb) end, callback)
end

--- Durable: input { label }, a joint account the actor owns. The result has
--- accountId, label and number?. Needs accounts.manage.
function FSX.accounts.create(actor, input, operationId, callback)
    return async(function(cb) return core:fsxAccountsCreate(actor, input, operationId, cb) end, callback)
end

--- Durable: input { accountId, characterId, role }, role 'manage',
--- 'withdraw', 'deposit' or 'view'. Needs accounts.manage.
function FSX.accounts.addMember(actor, input, operationId, callback)
    return async(function(cb) return core:fsxAccountsAddMember(actor, input, operationId, cb) end, callback)
end

--- Durable: input { accountId, characterId }. Needs accounts.manage.
function FSX.accounts.removeMember(actor, input, operationId, callback)
    return async(function(cb) return core:fsxAccountsRemoveMember(actor, input, operationId, cb) end, callback)
end

--- Durable: input { accountId, characterId, role }. Needs accounts.manage.
function FSX.accounts.setRole(actor, input, operationId, callback)
    return async(function(cb) return core:fsxAccountsSetRole(actor, input, operationId, cb) end, callback)
end

--- Durable: input { accountId, amount } from the actor's default kind.
--- Needs accounts.move. Its money.changed notices precede the callback.
function FSX.accounts.deposit(actor, input, operationId, callback)
    return async(function(cb) return core:fsxAccountsDeposit(actor, input, operationId, cb) end, callback)
end

--- Durable: input { accountId, amount } into the actor's default kind.
function FSX.accounts.withdraw(actor, input, operationId, callback)
    return async(function(cb) return core:fsxAccountsWithdraw(actor, input, operationId, cb) end, callback)
end

--- Durable: input { accountId, amount, reason } and exactly one of
--- toCharacterId, toAccountId and toNumber. Needs accounts.move.
function FSX.accounts.transfer(actor, input, operationId, callback)
    return async(function(cb) return core:fsxAccountsTransfer(actor, input, operationId, cb) end, callback)
end

--- The actor's joint accounts: `{ items = { { accountId, number?, label,
--- ownerId, role, balance, currency } } }`. Needs money.read.
function FSX.accounts.list(actor, callback)
    return async(function(cb) return core:fsxAccountsList(actor, cb) end, callback)
end

--- One joint account of the actor, as in list, with `members = {
--- { characterId, role } }`. Needs money.read.
function FSX.accounts.get(actor, accountId, callback)
    return async(function(cb) return core:fsxAccountsGet(actor, accountId, cb) end, callback)
end

--- One page of a joint account's ledger entries, newest first, as
--- FSX.money.history: `{ items, nextCursor? }`. Needs money.read.
function FSX.accounts.history(actor, accountId, cursor, callback)
    return async(function(cb) return core:fsxAccountsHistory(actor, accountId, cursor, cb) end, callback)
end

--- Durable, resource-level: input { stashId, label, slotLimit, massLimitG,
--- owner? }, owner nil, { characterId } or { groupId, minGrade?, onDuty? }.
--- Needs stash.manage; mint the ID with FSX.operation.new(nil).
function FSX.stash.define(input, operationId, callback)
    return async(function(cb) return core:fsxStashDefine(input, operationId, cb) end, callback)
end

--- Durable, resource-level: input { stashId }, a stash this resource defined.
function FSX.stash.remove(input, operationId, callback)
    return async(function(cb) return core:fsxStashRemove(input, operationId, cb) end, callback)
end

--- The options of spawn or despawn as plain fields; with an actor and no
--- operationId, a fresh one when `minting`. Returns the copy, or nil and
--- an error.
local function entityOptions(options, fields, minting)
    if options ~= nil and type(options) ~= 'table' then
        return nil, failure('INVALID_ARGUMENT', 'options must be a table', 'fix')
    end
    local o = {}
    for _, k in ipairs(fields) do
        if options and options[k] ~= nil then o[k] = options[k] end
    end
    if minting(o) and o.actor and o.operationId == nil then
        local id, err = FSX.operation.new(o.actor)
        if not id then
            return nil, err
        end
        o.operationId = id
    end
    return o
end

local SPAWN_FIELDS = { 'actor', 'operationId', 'markOut', 'type', 'bucket', 'persistent', 'warp' }
local DESPAWN_FIELDS = { 'actor', 'operationId', 'store' }

--- Spawn registered vehicle `vehicleId` at `coords` facing `heading`: reads
--- it (vehicle.read), creates the entity with its plate, links it, sends its
--- props to the entity's owner and, with `options.actor`, marks it out
--- (vehicle.store; an operation ID is minted unless `options.operationId`).
--- options: actor, operationId, markOut (default true with an actor), type
--- ('automobile'), bucket, persistent (spawn it again if something else
--- deletes it), warp (seat the actor's ped as driver). Async: `{ spawned =
--- true, vehicleId, entity, netId, plate, stored, receipt? }`, or `{ spawned
--- = false, receipt }` when the core declined the mark.
function FSX.vehicles.spawn(vehicleId, coords, heading, options, callback)
    local o, err = entityOptions(options, SPAWN_FIELDS, function(x) return x.markOut ~= false end)
    if not o then
        return async(function() return err end, callback)
    end
    return async(function(cb) return core:fsxVehiclesSpawn(vehicleId, point(coords), heading, o, cb) end, callback)
end

--- Despawn the spawned vehicle `ref` names: an entity, a net ID, `{ entity
--- = e }` or `{ netId = n }`. With `options.store` (`garage:<id>`,
--- `impound`, or true for where it was before the spawn) and
--- `options.actor`, it is stored first (vehicle.store) and deleted only
--- once that committed. Async: `{ despawned, vehicleId, stored?, receipt? }`.
function FSX.vehicles.despawn(ref, options, callback)
    local o, err = entityOptions(options, DESPAWN_FIELDS, function(x) return x.store ~= nil and x.store ~= false end)
    if not o then
        return async(function() return err end, callback)
    end
    return async(function(cb) return core:fsxVehiclesDespawn(ref, o, cb) end, callback)
end

--- The vehicleId of a spawned registered vehicle by entity or net ID, or
--- nil. Local; needs vehicle.read.
function FSX.vehicles.fromEntity(ref)
    local result = core:fsxVehiclesFromEntity(ref)
    return result[1], result[2]
end

--- `{ entity, netId }` of a registered vehicle's spawned entity, or nil.
--- Local; needs vehicle.read.
function FSX.vehicles.entityOf(vehicleId)
    local result = core:fsxVehiclesEntityOf(vehicleId)
    return result[1], result[2]
end

--- The active terms of an allowed offer. Reserves nothing.
function FSX.shop.offer(actor, offerId, callback)
    return async(function(cb) return core:fsxShopOffer(actor, offerId, cb) end, callback)
end

--- Durable: input { offerId, offerVersion, quantity } as confirmed by the
--- player. Reuse the order's operation ID for every retry.
function FSX.shop.purchase(actor, input, operationId, callback)
    return async(function(cb) return core:fsxShopPurchase(actor, input, operationId, cb) end, callback)
end

-- ------------------------------------------------------------ presentation

--- Players see SDK text through one configured presentation resource: the
--- server ConVar `fsx_presentation` names it (default `fsx_text`), and it
--- handles the client event `<name>:text` with one plain-text string. The
--- text is valid UTF-8, has no control characters and is at most
--- MAX_TEXT bytes; the resource renders it as plain text, never as markup.
local PRESENTATION = 'fsx_text'
local MAX_TEXT = 240

local function presentation()
    local name = GetConvar('fsx_presentation', PRESENTATION)
    if type(name) ~= 'string' or #name > 64 or not name:match('^[%w_%-]+$') then
        return nil
    end
    return name
end

--- `text` as plain text for the channel, or nil if it is not a string of
--- valid UTF-8. Control characters (C0, DEL, C1), line and paragraph
--- separators and bidirectional overrides become spaces; long text is cut
--- at a character boundary.
local function plain(text)
    if type(text) ~= 'string' or not utf8.len(text) then
        return nil
    end
    text = text:gsub('%c', ' ')
        :gsub('\xC2[\x80-\x9F]', ' ')
        :gsub('\xE2\x80[\xA8-\xAE]', ' ')
        :gsub('\xE2\x81[\xA6-\xA9]', ' ')
    if #text > MAX_TEXT then
        local cut = MAX_TEXT
        while cut > 0 and (text:byte(cut + 1) & 0xC0) == 0x80 do
            cut = cut - 1
        end
        text = text:sub(1, cut)
    end
    return text
end

--- Send already plain text to one player: never a broadcast.
local function present(source, text)
    if math.type(source) ~= 'integer' or source < 1 then
        return nil, failure('INVALID_ARGUMENT', 'a reply goes to one player', 'fix')
    end
    local name = presentation()
    if not name or GetResourceState(name) ~= 'started' then
        return nil, failure('UNAVAILABLE', 'the presentation resource is not started', 'backoff')
    end
    TriggerClientEvent(name .. ':text', source, text)
    return true, nil
end

--- Text to the player a current handle belongs to, through the
--- presentation channel. `nil, STALE_SESSION` once the handle is no
--- longer current: a stale handle never reaches a different player.
local function notify(handle, text, source)
    if stopped then
        return nil, failure('STALE_SESSION', 'this resource has stopped', 'never')
    end
    local clean = plain(text)
    if not clean then
        return nil, failure('INVALID_ARGUMENT', 'text must be a UTF-8 string', 'fix')
    end
    local current = core:fsxSource(handle)
    current = current and math.tointeger(current)
    if not current or (source ~= nil and current ~= source) then
        return nil, failure('STALE_SESSION', 'that player is no longer current', 'refresh')
    end
    return present(current, clean)
end

--- Show `text` to the player of a current actor or account handle, through
--- the configured presentation resource. Local.
function FSX.notify(handle, text)
    return notify(handle, text)
end

-- ------------------------------------------------------------ RPC and locale

FSX.rpc = FSX.rpc or {}
-- RPC name -> the handler registered with fsx_core
local rpcs = {}

--- Offer RPC `name` to the clients' FSX.rpc.call. fsx_core checks each
--- request first (rate, size, name); `handler(source, args)` then runs in
--- a coroutine of this resource with the runtime's source, never an
--- identity from `args`: derive the actor with FSX.actor(source). It
--- returns the reply value, or nil and `{ code, message }`; an error in it
--- answers UNAVAILABLE and is logged here.
local function offer(name, handler)
    return core:fsxRpcRegister(name, function(source, args, respond)
        if stopped then
            return
        end
        CreateThread(function()
            if stopped or rpcs[name] ~= handler then
                return respond(nil, failure('UNAVAILABLE', 'that RPC is gone', 'backoff'))
            end
            local ok, value, err = xpcall(handler, debug.traceback, math.tointeger(source) or source, args)
            if not ok then
                print(('[fsx] rpc %s failed: %s'):format(name, tostring(value)))
                return respond(nil, failure('UNAVAILABLE', 'the handler failed', 'backoff'))
            end
            if value == nil and err ~= nil then
                return respond(nil, err)
            end
            respond(value)
        end)
    end)
end

--- Register an RPC. Returns an idempotent dispose function, or nil and an
--- error.
function FSX.rpc.register(name, handler)
    if type(name) ~= 'string' then
        return nil, failure('INVALID_ARGUMENT', 'name must be a string', 'fix')
    end
    if type(handler) ~= 'function' then
        return nil, failure('INVALID_ARGUMENT', 'handler must be a function', 'fix')
    end
    if rpcs[name] then
        return nil, failure('INVALID_ARGUMENT', 'that RPC is registered; dispose it first', 'fix')
    end
    local ok, refused = pcall(offer, name, handler)
    if not ok then
        return nil, failure('UNAVAILABLE', 'fsx_core is not started', 'backoff')
    end
    if refused then
        return nil, refused
    end
    rpcs[name] = handler
    local disposed = false
    return function()
        if not disposed then
            disposed = true
            if rpcs[name] == handler then
                rpcs[name] = nil
                pcall(function() core:fsxRpcUnregister(name) end)
            end
        end
    end
end

--- Ask player `source`'s client for `name`: the client SDK of this same
--- resource answers through FSX.rpc.handle. `args` is at most 64 KiB as JSON;
--- `options.timeoutMs` defaults to 10000 (at most 60000), after which the
--- answer is DEADLINE_EXCEEDED. Only the first answer of that player to this
--- request counts. A client value is input: check it. Async.
function FSX.rpc.ask(source, name, args, options, callback)
    if options ~= nil and type(options) ~= 'table' then
        return nil, failure('INVALID_ARGUMENT', 'options must be a table', 'fix')
    end
    local timeoutMs = options and math.tointeger(options.timeoutMs) or nil
    return async(function(cb) return core:fsxRpcAsk(source, name, args, timeoutMs, cb) end, callback)
end

-- ------------------------------------------------------------ item use

-- item ID -> the handler registered with fsx_core
local uses = {}

--- The context of one use: the adapter's fields and `consume`.
local function useContext(raw)
    local ctx = type(raw) == 'table' and raw or {}
    ctx.source = math.tointeger(ctx.source) or ctx.source
    ctx.slot = math.tointeger(ctx.slot) or ctx.slot
    --- `inventory.use` for this slot as this resource: removes the item's
    --- `consume` units and applies its statuses. Async.
    function ctx.consume(operationId, callback)
        return FSX.inventory.use(ctx.actor, {
            slot = ctx.slot, itemId = ctx.itemId, expectedVersion = ctx.expectedVersion, instanceId = ctx.instanceId,
        }, operationId, callback)
    end
    return ctx
end

local function offerUse(itemId, handler)
    return core:fsxInventoryOnUse(itemId, function(raw, respond)
        if stopped then
            return
        end
        CreateThread(function()
            if stopped or uses[itemId] ~= handler then
                return respond(nil, failure('UNAVAILABLE', 'that item handler is gone', 'backoff'))
            end
            local ok, value, err = xpcall(handler, debug.traceback, useContext(raw))
            if not ok then
                print(('[fsx] item use %s failed: %s'):format(itemId, tostring(value)))
                return respond(nil, failure('UNAVAILABLE', 'the item handler failed', 'backoff'))
            end
            if value == nil and err ~= nil then
                return respond(nil, err)
            end
            respond(value)
        end)
    end, function(err)
        -- The catalog arrived and names another resource: not handled here.
        if uses[itemId] == handler then
            uses[itemId] = nil
        end
        print(('[fsx] item use %s refused: %s'):format(itemId, type(err) == 'table' and tostring(err.message) or '?'))
    end)
end

--- Handle uses of `itemId`: accepted only when the catalog's
--- `[items.<id>.use] handler` names this resource. `handler(ctx)` runs in a
--- coroutine of this resource with ctx { source, actor, slot, itemId,
--- instanceId?, metadata?, quantity, label, expectedVersion, requestedBy }
--- and `ctx.consume(operationId)`, and returns the reply for the screen, or
--- nil and an error. Returns an idempotent dispose function, or nil and an
--- error. Registered before the adapter knows the catalog, it is dropped with
--- a printed `refused` line if the catalog names another resource.
function FSX.inventory.onUse(itemId, handler)
    if type(itemId) ~= 'string' then
        return nil, failure('INVALID_ARGUMENT', 'itemId must be a string', 'fix')
    end
    if type(handler) ~= 'function' then
        return nil, failure('INVALID_ARGUMENT', 'handler must be a function', 'fix')
    end
    if uses[itemId] then
        return nil, failure('INVALID_ARGUMENT', 'that item has a handler; dispose it first', 'fix')
    end
    local ok, refused = pcall(offerUse, itemId, handler)
    if not ok then
        return nil, failure('UNAVAILABLE', 'fsx_core is not started', 'backoff')
    end
    if refused then
        return nil, refused
    end
    uses[itemId] = handler
    local disposed = false
    return function()
        if not disposed then
            disposed = true
            if uses[itemId] == handler then
                uses[itemId] = nil
                pcall(function() core:fsxInventoryOffUse(itemId) end)
            end
        end
    end
end

-- ------------------------------------------------------------ script logs

--- Send `fields` (a table of names to scalars or tables; `title` becomes
--- the title) to the log sink of `category`: a built-in one or any
--- category with a ConVar `fsx_log_webhook_<category>`. Identifiers are
--- redacted, sizes bounded and each resource rate-limited (OVERLOADED).
--- Local: returns true when queued, false without a sink, or false and an
--- error.
function FSX.log(category, fields)
    local ok, result = pcall(function() return core:fsxLog(category, fields) end)
    if not ok or type(result) ~= 'table' then
        return false, failure('UNAVAILABLE', 'fsx_core is not started', 'backoff')
    end
    return result[1] == true, result[2]
end

-- ------------------------------------------------------------ platform services

--- Call an fsx_core export that may be missing (fsx_core stopped).
local function local_(fn)
    local ok, result = pcall(fn)
    if not ok then
        return nil, failure('UNAVAILABLE', 'fsx_core is not started', 'backoff')
    end
    return result
end

--- Move joined player `source` to routing bucket `bucket` (0-2147483647).
--- `options`: `lockdown` ('strict', 'relaxed' or 'inactive') and
--- `population` (boolean) for that bucket, and `save = false` to skip
--- saving `session.bucket` (saved with session.save when this resource
--- holds session.write and the player is ready). Local: true, or nil and
--- an error.
function FSX.buckets.set(source, bucket, options)
    local err, problem = local_(function() return core:fsxBucketSet(source, bucket, options) end)
    if problem or err then
        return nil, problem or err
    end
    return true
end

--- A joined player's routing bucket, or nil. Local.
function FSX.buckets.get(source)
    return (local_(function() return core:fsxBucketGet(source) end))
end

--- The joined players in `bucket`, ordered by server ID, from the
--- adapter's index (one map read). Local: the list, or nil and an error.
function FSX.buckets.players(bucket)
    local result, problem = local_(function() return core:fsxBucketPlayers(bucket) end)
    if problem then
        return nil, problem
    end
    return result[1], result[2]
end

--- Move a server entity to `bucket`, with the same bucket `options` as
--- FSX.buckets.set. Local: true, or nil and an error.
function FSX.buckets.setEntity(entity, bucket, options)
    local err, problem = local_(function() return core:fsxBucketSetEntity(entity, bucket, options) end)
    if problem or err then
        return nil, problem or err
    end
    return true
end

--- Set a bucket's entity lockdown mode ('strict', 'relaxed' or
--- 'inactive') and, when given, whether it has ambient population.
--- Local: true, or nil and an error.
function FSX.buckets.lockdown(bucket, mode, population)
    local err, problem = local_(function() return core:fsxBucketLockdown(bucket, mode, population) end)
    if problem or err then
        return nil, problem or err
    end
    return true
end

--- Every SDK command of every resource, for help menus: a list of `{
--- name, resource, usage, ace, params, aliases }` by name. Local.
function FSX.commands.list()
    local list = local_(function() return core:fsxCommands() end)
    return type(list) == 'table' and list or {}
end

-- cron key -> { spec, fn, id } of this resource, offered again when fsx_core restarts
local crons = {}
local cronKey = 0

local function offerCron(entry)
    local result, problem = local_(function()
        return core:fsxCron(entry.spec, function(info)
            if stopped or crons[entry.key] ~= entry then
                return
            end
            CreateThread(function()
                local ok, why = xpcall(entry.fn, debug.traceback, info)
                if not ok then
                    print(('[fsx] cron job failed: %s'):format(tostring(why)))
                end
            end)
        end)
    end)
    if problem then
        return nil, problem
    end
    if type(result) ~= 'table' or result[2] then
        return nil, type(result) == 'table' and result[2] or failure('UNAVAILABLE', 'fsx_core did not answer', 'backoff')
    end
    entry.id = result[1]
    return true
end

--- Run `fn(info)` in a coroutine on a schedule: a cron expression ('*/5 * * *
--- *': minute hour day month weekday), `{ at = 'HH:MM' }` daily or `{ every =
--- seconds }`, in the server's local time. One timer in fsx_core serves every
--- job; a missed run runs once, late. `info` is `{ id, due, at }` in Unix ms.
--- Returns an idempotent dispose function, or nil and an error.
function FSX.cron(spec, fn)
    if type(fn) ~= 'function' then
        return nil, failure('INVALID_ARGUMENT', 'fn must be a function', 'fix')
    end
    cronKey = cronKey + 1
    local entry = { key = cronKey, spec = spec, fn = fn }
    crons[entry.key] = entry
    local ok, problem = offerCron(entry)
    if not ok then
        crons[entry.key] = nil
        return nil, problem
    end
    return function()
        if crons[entry.key] == entry then
            crons[entry.key] = nil
            local id = entry.id
            pcall(function() core:fsxCronCancel(id) end)
        end
    end
end

--- Send client event `event` with the same arguments to many players
--- (`sources` a list of server IDs, or -1 for everyone): checked and
--- encoded once, at most 64 KiB as JSON, joined players only, each once;
--- large lists go out in batches over a few server frames. Arguments may
--- not be nil except at the end. Local: the number of players, or nil
--- and an error.
function FSX.triggerClients(event, sources, ...)
    local n = select('#', ...)
    local args = { ... }
    while n > 0 and args[n] == nil do
        n = n - 1
    end
    for i = 1, n do
        if args[i] == nil then
            return nil, failure('INVALID_ARGUMENT', 'arguments may not be nil except at the end', 'fix')
        end
    end
    local result, problem = local_(function() return core:fsxTriggerClients(event, sources, args) end)
    if problem then
        return nil, problem
    end
    return result[1], result[2]
end

-- rate limit key -> { tokens, at }
local limits, limitCount = {}, 0
local MAX_LIMIT_KEYS = 10000

--- A token bucket per `key` in this resource: `burst` calls at once,
--- refilled `perSecond`. Returns true when this call is allowed, false
--- and the milliseconds until it would be, or nil and an error for bad
--- arguments. Local.
function FSX.rateLimit(key, burst, perSecond)
    if (type(key) ~= 'string' and math.type(key) ~= 'integer') or type(burst) ~= 'number' or burst < 1
        or type(perSecond) ~= 'number' or not (perSecond > 0) then
        return nil, failure('INVALID_ARGUMENT', 'key, burst >= 1 and perSecond > 0 are required', 'fix')
    end
    local now = GetGameTimer()
    local b = limits[key]
    if not b then
        if limitCount >= MAX_LIMIT_KEYS then
            -- Forget buckets that have refilled: they hold no state.
            for k, v in pairs(limits) do
                if v.tokens + (now - v.at) / 1000 * v.perSecond >= v.burst then
                    limits[k], limitCount = nil, limitCount - 1
                end
            end
            if limitCount >= MAX_LIMIT_KEYS then
                return false, 1000
            end
        end
        b = { tokens = burst, at = now }
        limits[key], limitCount = b, limitCount + 1
    end
    b.burst, b.perSecond = burst, perSecond
    b.tokens = math.min(burst, b.tokens + (now - b.at) / 1000 * perSecond)
    b.at = now
    if b.tokens >= 1 then
        b.tokens = b.tokens - 1
        return true
    end
    return false, math.ceil((1 - b.tokens) / perSecond * 1000)
end

-- language -> the parsed `locales/<lang>.json`, or false when missing
local locales = {}

--- The strings of `locales/<lang>.json` in this resource, or nil.
local function strings(lang)
    if locales[lang] == nil then
        local text = LoadResourceFile(RESOURCE, ('locales/%s.json'):format(lang))
        local ok, value = pcall(function() return text and json.decode(text) end)
        locales[lang] = ok and type(value) == 'table' and value or false
    end
    return locales[lang] or nil
end

--- A flat key, or a dotted path through nested tables, to a string.
local function lookup(lang, key)
    local t = strings(lang)
    if not t then
        return nil
    end
    local v = t[key]
    if v == nil then
        v = t
        for part in key:gmatch('[^.]+') do
            v = type(v) == 'table' and v[part] or nil
        end
    end
    return type(v) == 'string' and v or nil
end

-- The language, read from `fsx_locale` at most once a second while
-- FSX.locale is in use: a caller every frame reads the ConVar about once a
-- second instead of every frame. A change shows within a second, and at
-- once where FXServer reports ConVar changes. A second without a call
-- stops the refresh; the next call reads the ConVar again.
local LOCALE_REFRESH_MS = 1000
local lang, langLoop, langUsed = nil, false, false

local function readLanguage()
    local l = GetConvar('fsx_locale', 'en')
    if type(l) ~= 'string' or not l:match('^[a-z][a-z0-9_%-]*$') or #l > 16 then
        l = 'en'
    end
    return l
end

if type(AddConvarChangeListener) == 'function' then
    pcall(AddConvarChangeListener, 'fsx_locale', function()
        if lang ~= nil then lang = readLanguage() end
    end)
end

local function language()
    langUsed = true
    if langLoop and lang ~= nil then
        return lang
    end
    lang = readLanguage()
    if not langLoop and not stopped then
        langLoop = true
        langUsed = false
        CreateThread(function()
            while not stopped do
                Wait(LOCALE_REFRESH_MS)
                if not langUsed then
                    break
                end
                langUsed = false
                lang = readLanguage()
            end
            langLoop = false
            lang = nil
        end)
    end
    return lang
end

--- The text for `key` in the language of ConVar `fsx_locale` (default
--- `en`), from this resource's `locales/<lang>.json`, then English, then
--- the key itself. `{name}` takes `vars.name`; an unknown name stays.
function FSX.locale(key, vars)
    if type(key) ~= 'string' then
        return ''
    end
    local lang = language()
    local text = lookup(lang, key) or (lang ~= 'en' and lookup('en', key)) or key
    return (text:gsub('{([%w_]+)}', function(name)
        local v = type(vars) == 'table' and vars[name] or nil
        if v == nil then
            return nil
        end
        return tostring(v)
    end))
end

-- ------------------------------------------------------------ commands

local MAX_ARGS = 16
local MAX_ARG_BYTES = 64
local MAX_TEXT_ARG = 128
local INT_MIN, INT_MAX = -2147483648, 2147483647
-- command name -> live registration, or false once disposed
local commands = {}
-- alias -> the command name it runs
local aliasOf = {}
-- command names registered with FXServer; it has no unregister
local native = {}

local TYPES = {
    integer = true, word = true, text = true, choice = true, player = true,
    item = true, weapon = true, coords = true,
}

--- Check an argument spec list: `{ name, type, min, max, maxLength,
--- values, optional }` with type `integer`, `word`, `text`, `choice`,
--- `player`, `item`, `weapon` or `coords`.
local function compile(list)
    if list == nil then
        return {}
    end
    if type(list) ~= 'table' or #list > MAX_ARGS then
        return nil, 'args must be a list of at most 16 specs'
    end
    local out, optional = {}, false
    for i, a in ipairs(list) do
        if type(a) ~= 'table' or type(a.name) ~= 'string' or not a.name:match('^[%a_][%w_]*$') then
            return nil, ('args[%d] needs a name'):format(i)
        end
        local kind = a.type
        if not TYPES[kind] then
            return nil, ('args[%d] type must be integer, word, text, choice, player, item, weapon or coords'):format(i)
        end
        if kind == 'text' and i ~= #list then
            return nil, 'a text argument must be the last'
        end
        local values
        if kind == 'choice' then
            if type(a.values) ~= 'table' or #a.values == 0 then
                return nil, ('args[%d] needs values'):format(i)
            end
            values = {}
            for j, v in ipairs(a.values) do
                if type(v) ~= 'string' or v == '' then
                    return nil, ('args[%d] values must be words'):format(i)
                end
                values[j] = v:lower()
            end
        end
        for j = 1, i - 1 do
            if out[j].name == a.name then
                return nil, ('args[%d] repeats the name %s'):format(i, a.name)
            end
        end
        if optional and not a.optional then
            return nil, 'a required argument cannot follow an optional one'
        end
        optional = optional or a.optional == true
        out[i] = {
            name = a.name,
            type = kind,
            optional = a.optional == true,
            min = math.tointeger(a.min) or INT_MIN,
            max = math.tointeger(a.max) or INT_MAX,
            maxLength = (kind == 'player' or kind == 'coords') and 32 or math.tointeger(a.maxLength) or (kind == 'text' and MAX_TEXT_ARG or MAX_ARG_BYTES),
            values = values,
            self = a.self ~= false,
        }
    end
    return out
end

local function usage(name, spec, custom)
    if type(custom) == 'string' then
        return custom
    end
    local parts = { '/' .. name }
    for _, a in ipairs(spec) do
        local label = a.type == 'choice' and table.concat(a.values, '|')
            or a.type == 'coords' and (a.name .. ': x y z|me|waypoint') or a.name
        parts[#parts + 1] = a.optional and ('[' .. label .. ']') or ('<' .. label .. '>')
    end
    return 'Usage: ' .. table.concat(parts, ' ')
end

local function oneOf(values, text)
    for _, v in ipairs(values) do
        if v == text then
            return true
        end
    end
    return false
end

local NUMBER = '^%-?%d+%.?%d*$'

--- A `coords` argument from the words at `i`: the value and how many
--- words it took, or nil. Three numbers, `x,y,z`, `me` or `waypoint`
--- (resolved when the command runs).
local function coordsAt(words, i)
    local w = words[i]
    local lower = w:lower()
    if lower == 'me' or lower == 'waypoint' or lower == 'wp' then
        return { kind = lower == 'me' and 'me' or 'waypoint' }, 1
    end
    local x, y, z = w:match('^(%-?[%d.]+),(%-?[%d.]+),(%-?[%d.]+)$')
    local used = 1
    if not x and words[i + 2] and w:match(NUMBER) and words[i + 1]:match(NUMBER) and words[i + 2]:match(NUMBER) then
        x, y, z, used = w, words[i + 1], words[i + 2], 3
    end
    x, y, z = tonumber(x), tonumber(y), tonumber(z)
    if not x or not y or not z or math.abs(x) > 100000 or math.abs(y) > 100000 or math.abs(z) > 10000 then
        return nil
    end
    return { kind = 'xyz', x = x + 0.0, y = y + 0.0, z = z + 0.0 }, used
end

--- Convert raw command words by `spec`: a list of values, also keyed by
--- name, or nil when the words do not fit. A `coords` argument may take
--- three words; `item` and `weapon` words are checked when the command
--- runs.
local function parse(spec, words)
    if type(words) ~= 'table' or #words > 64 then
        return nil
    end
    for _, w in ipairs(words) do
        if type(w) ~= 'string' or #w > MAX_TEXT_ARG or not utf8.len(w) or w:find('%c') then
            return nil
        end
    end
    local values, at = {}, 1
    for i, a in ipairs(spec) do
        local word = words[at]
        if a.type == 'text' and word ~= nil then
            word = table.concat(words, ' ', at)
        end
        local value, used = nil, 1
        if word == nil or word == '' then
            if not a.optional then
                return nil
            end
        elseif a.type == 'integer' then
            value = word:match('^%-?%d+$') and math.tointeger(tonumber(word))
            if not value or value < a.min or value > a.max then
                return nil
            end
        elseif a.type == 'choice' then
            value = word:lower()
            if not oneOf(a.values, value) then
                return nil
            end
        elseif a.type == 'coords' then
            value, used = coordsAt(words, at)
            if not value then
                return nil
            end
        elseif a.type == 'item' or a.type == 'weapon' then
            value = word:lower()
            if #value > 64 or not value:match('^[a-z0-9_.%-]+$') then
                return nil
            end
        else
            if #word > a.maxLength then
                return nil
            end
            value = word
        end
        if a.type == 'text' then
            used = #words - at + 1
        end
        at = at + (word ~= nil and used or 0)
        values[i] = value
        values[a.name] = value
    end
    if at <= #words then
        return nil
    end
    return values
end

--- Offer a command's chat suggestion: the usage line and argument names,
--- for the players who pass its ACE. A convenience only.
local function suggest(name, reg)
    local params = {}
    for _, a in ipairs(reg.spec) do
        local help = a.type == 'choice' and table.concat(a.values, '|') or a.type
        params[#params + 1] = { name = a.name, help = a.optional and ('optional ' .. help) or help }
    end
    pcall(function() core:fsxSuggest(name, reg.usage, params, reg.ace) end)
    for _, alias in ipairs(reg.aliases) do
        local line = reg.usage:gsub('/' .. name, '/' .. alias, 1)
        pcall(function() core:fsxSuggest(alias, line, params, reg.ace, name) end)
    end
end

-- Base-game weapon names (without WEAPON_) a `weapon` argument accepts
-- besides the catalog's weapon items.
local WEAPONS = {}
for w in ([[
dagger bat bottle crowbar unarmed flashlight golfclub hammer hatchet knuckle knife machete switchblade
nightstick wrench battleaxe poolcue stone_hatchet pistol pistol_mk2 combatpistol appistol stungun pistol50
snspistol snspistol_mk2 heavypistol vintagepistol flaregun marksmanpistol revolver revolver_mk2 doubleaction
raypistol ceramicpistol navyrevolver gadgetpistol pistolxm3 microsmg smg smg_mk2 assaultsmg combatpdw
machinepistol minismg raycarbine tecpistol pumpshotgun pumpshotgun_mk2 sawnoffshotgun assaultshotgun
bullpupshotgun musket heavyshotgun dbshotgun autoshotgun combatshotgun assaultrifle assaultrifle_mk2
carbinerifle carbinerifle_mk2 advancedrifle specialcarbine specialcarbine_mk2 bullpuprifle bullpuprifle_mk2
compactrifle militaryrifle heavyrifle tacticalrifle mg combatmg combatmg_mk2 gusenberg sniperrifle
heavysniper heavysniper_mk2 marksmanrifle marksmanrifle_mk2 precisionrifle rpg grenadelauncher
grenadelauncher_smoke minigun firework railgun hominglauncher compactlauncher rayminigun emplauncher
grenade bzgas molotov stickybomb proxmine snowball pipebomb ball smokegrenade flare acidpackage
petrolcan fireextinguisher hazardcan fertilizercan
]]):gmatch('%S+') do
    WEAPONS[w] = true
end

--- The catalog's items by ID, read as this resource (inventory.read), or nil.
local function catalogItems()
    local catalog = FSX.inventory.catalog()
    if type(catalog) ~= 'table' or type(catalog.items) ~= 'table' then
        return nil
    end
    local byId = {}
    for _, item in ipairs(catalog.items) do
        if type(item) == 'table' and type(item.id) == 'string' then
            byId[item.id] = item
        end
    end
    return byId
end

--- A coords value: a vector3 where the runtime has one.
local function vec(x, y, z)
    if vector3 then
        return vector3(x, y, z)
    end
    return { x = x, y = y, z = z }
end

--- Resolve the `item`, `weapon` and `coords` arguments, in the command's
--- coroutine. Returns true, or nil and the text to show.
local function resolveLate(spec, args, source)
    local items
    for i, a in ipairs(spec) do
        local v = args[i]
        if v ~= nil and (a.type == 'item' or a.type == 'weapon') then
            if items == nil then
                items = catalogItems() or false
            end
            local item = items and items[v]
            if a.type == 'item' then
                if items == false then
                    return nil, 'Items cannot be checked right now.'
                end
                if not item then
                    return nil, ('There is no item %s.'):format(v)
                end
                args[i] = v
            elseif item and type(item.weapon) == 'table' and type(item.weapon.hash) == 'string' then
                args[i] = { itemId = v, name = item.weapon.hash:upper() }
            else
                local base = v:gsub('^weapon_', '')
                if not WEAPONS[base] then
                    return nil, ('There is no weapon %s.'):format(v)
                end
                args[i] = { name = 'WEAPON_' .. base:upper() }
            end
        elseif v ~= nil and a.type == 'coords' then
            if v.kind == 'xyz' then
                args[i] = vec(v.x, v.y, v.z)
            elseif source == 0 then
                return nil, 'The console has no position.'
            elseif v.kind == 'me' then
                local c = GetEntityCoords(GetPlayerPed(source))
                args[i] = vec(c.x + 0.0, c.y + 0.0, c.z + 0.0)
            else
                local w = FSX.rpc.ask(source, 'fsx:waypoint', {}, { timeoutMs = 5000 })
                local x, y, z = type(w) == 'table' and tonumber(w.x), type(w) == 'table' and tonumber(w.y), type(w) == 'table' and tonumber(w.z)
                if not x or not y or not z or math.abs(x) > 100000 or math.abs(y) > 100000 or math.abs(z) > 10000 then
                    return nil, 'Set a waypoint on the map first.'
                end
                args[i] = vec(x + 0.0, y + 0.0, z + 0.0)
            end
        end
        args[a.name] = args[i]
    end
    return true
end

--- Plain text to a player, or to the server console for source 0.
local function say(source, text)
    if source == 0 then
        print(('[fsx] %s'):format(plain(text) or ''))
        return true, nil
    end
    return present(source, text)
end

--- The ready player a command word names: `me`, a server ID, or a public
--- number of any kind (with profile.lookup). Returns the entry, or nil and
--- the text to show.
local function resolvePlayer(word, source, spec)
    local entry, problem
    if word:lower() == 'me' then
        if source == 0 then
            return nil, 'The console is not a player.'
        end
        entry = FSX.find(source)
    elseif word:match('^%d+$') and #word <= 5 then
        entry = FSX.find(math.tointeger(tonumber(word)))
    else
        entry, problem = FSX.find({ value = word })
        if problem and problem.code == 'INVALID_ARGUMENT' and problem.message:find('several') then
            return nil, ('%s names more than one player; use their server ID.'):format(word)
        end
    end
    if not entry then
        return nil, ('No player %s is online.'):format(word)
    end
    if not spec.self and entry.source == source then
        return nil, 'You cannot choose yourself here.'
    end
    return entry
end

--- Run command `name` for `source`, now that this resource is registered.
local function admit(name, reg, source, words)
    -- With the core link down no handle is current: say so, rather than
    -- asking the player to choose a character they already chose.
    local status = core:fsxStatus()
    if not status or status.link ~= 'active' then
        return say(source, 'The server is reconnecting. Try again in a moment.')
    end
    local handle
    if source == 0 then
        handle = nil -- the console: no character, and it holds every ACE
    elseif reg.selecting then
        handle = FSX.account(source)
        if not handle then
            return present(source, 'Use this while choosing a character.')
        end
    else
        handle = FSX.actor(source)
        if not handle then
            return present(source, 'Select a character first.')
        end
    end
    if source ~= 0 and reg.ace and not IsPlayerAceAllowed(tostring(source), reg.ace) then
        return present(source, 'You may not use this command.')
    end
    local args = parse(reg.spec, words)
    if not args then
        return say(source, reg.usage)
    end
    for i, a in ipairs(reg.spec) do
        if a.type == 'player' and args[i] ~= nil then
            local entry, why = resolvePlayer(args[i], source, a)
            if not entry then
                return say(source, why)
            end
            args[i] = entry
            args[a.name] = entry
        end
    end
    local ctx = { name = name, source = source, args = args }
    if source == 0 then
        ctx.console = true
        function ctx.reply(text)
            return say(0, text)
        end
    else
        if reg.selecting then
            ctx.account = handle
        else
            ctx.actor = handle
        end
        function ctx.reply(text)
            return notify(handle, text, source)
        end
    end
    CreateThread(function()
        if commands[name] ~= reg or stopped then
            return -- disposed before its turn
        end
        if reg.late then
            local resolved, why = resolveLate(reg.spec, args, source)
            if commands[name] ~= reg or stopped then
                return
            end
            if not resolved then
                return say(source, why)
            end
        end
        local ok, problem = xpcall(reg.handler, debug.traceback, ctx)
        if not ok then
            print(('[fsx] /%s failed: %s'):format(name, tostring(problem)))
        end
    end)
end

local function dispatch(typed, source, words)
    local name = aliasOf[typed] or typed
    local reg = commands[name]
    if not reg or stopped then
        return
    end
    source = math.tointeger(tonumber(source))
    if not source or source < 0 or (source == 0 and not reg.console) then
        print(('[fsx] /%s is a player command; the console cannot run it'):format(name))
        return
    end
    if registration() ~= 'pending' then
        return admit(name, reg, source, words)
    end
    -- This resource has just started, or the core link has just come back:
    -- wait for the registration before looking for the player's handle.
    CreateThread(function()
        local state = registered()
        if commands[name] ~= reg or stopped then
            return
        end
        if state == nil or state == 'pending' or state == 'failed' then
            return say(source, 'The server is still starting. Try again in a moment.')
        end
        admit(name, reg, source, words)
    end)
end

--- Register a player command. The handler runs in a coroutine of this
--- resource, only for a ready actor (or, with `selecting`, a player choosing
--- a character) who passes the command policy and whose words fit `args`; the
--- console only with `console = true`. A `player` argument arrives as `{
--- source, actor }`; an `item` as a catalog item ID, a `weapon` as `{ name =
--- 'WEAPON_X', itemId? }` and `coords` as a vector3. `aliases` are more names
--- for the same command. Returns an idempotent dispose function.
function FSX.command(name, handler, options)
    if type(name) ~= 'string' or #name > 32 or not name:match('^[a-z][a-z0-9_]*$') then
        return nil, failure('INVALID_ARGUMENT', 'name must be 1-32 lowercase letters, digits or underscores', 'fix')
    end
    if type(handler) ~= 'function' then
        return nil, failure('INVALID_ARGUMENT', 'handler must be a function', 'fix')
    end
    if options ~= nil and type(options) ~= 'table' then
        return nil, failure('INVALID_ARGUMENT', 'options must be a table', 'fix')
    end
    options = options or {}
    local spec, problem = compile(options.args)
    if not spec then
        return nil, failure('INVALID_ARGUMENT', problem, 'fix')
    end
    local ace = options.ace == true and ('command.' .. name) or options.ace
    if ace ~= nil and (type(ace) ~= 'string' or ace == '') then
        return nil, failure('INVALID_ARGUMENT', 'ace must be true or an ACE object name', 'fix')
    end
    if commands[name] or aliasOf[name] then
        return nil, failure('INVALID_ARGUMENT', 'that command is registered; dispose it first', 'fix')
    end
    -- A command that asks for `command.<name>` is a restricted command of
    -- FXServer, so the server's own groups decide who may use it. The kind of
    -- a name stays the same until the server restarts.
    local restricted = ace == 'command.' .. name
    if native[name] ~= nil and native[name] ~= (restricted and 'restricted' or 'open') then
        return nil, failure('INVALID_ARGUMENT', 'that name was registered with another kind of permission; choose another ace or restart the server', 'fix')
    end
    local aliases = {}
    if options.aliases ~= nil then
        if type(options.aliases) ~= 'table' or #options.aliases > 8 then
            return nil, failure('INVALID_ARGUMENT', 'aliases must be a list of at most 8 names', 'fix')
        end
        for _, alias in ipairs(options.aliases) do
            if type(alias) ~= 'string' or #alias > 32 or not alias:match('^[a-z][a-z0-9_]*$') or alias == name then
                return nil, failure('INVALID_ARGUMENT', 'an alias must be another 1-32 lowercase letters, digits or underscores', 'fix')
            end
            if commands[alias] or aliasOf[alias] then
                return nil, failure('INVALID_ARGUMENT', ('/%s is registered; dispose it first'):format(alias), 'fix')
            end
            aliases[#aliases + 1] = alias
        end
    end
    local late = false
    for _, a in ipairs(spec) do
        late = late or a.type == 'item' or a.type == 'weapon' or a.type == 'coords'
    end
    local reg = {
        aliases = aliases,
        late = late,
        handler = handler,
        spec = spec,
        ace = ace,
        selecting = options.selecting == true,
        console = options.console == true,
        usage = plain(usage(name, spec, options.usage)) or ('Usage: /' .. name),
    }
    commands[name] = reg
    for _, typed in ipairs({ name, table.unpack(aliases) }) do
        if typed ~= name then
            aliasOf[typed] = name
        end
        if not native[typed] then
            local shut = restricted and typed == name
            native[typed] = shut and 'restricted' or 'open'
            -- Any other object is checked by the SDK, which tells the player
            -- about a refusal. An alias asks for the object of its command.
            RegisterCommand(typed, function(source, words)
                dispatch(typed, source, words)
            end, shut)
        end
    end
    suggest(name, reg)
    local disposed = false
    return function()
        if not disposed then
            disposed = true
            if commands[name] == reg then
                commands[name] = false
                pcall(function() core:fsxUnsuggest(name) end)
                for _, alias in ipairs(aliases) do
                    aliasOf[alias] = nil
                    pcall(function() core:fsxUnsuggest(alias) end)
                end
            end
        end
    end
end

function reoffer()
    for entry in pairs(listeners) do
        entry.id = nil
        -- An actor's session ended with the old fsx_core.
        if entry.filter and entry.filter.actor then
            listeners[entry] = nil
        else
            local ok, problem = pcall(listen, entry)
            if not ok or problem then
                print(('[fsx] cannot listen to %s: %s'):format(tostring(entry.event), ok and problem.message or tostring(problem)))
            end
        end
    end
    for name, handler in pairs(rpcs) do
        pcall(offer, name, handler)
    end
    for itemId, handler in pairs(uses) do
        pcall(offerUse, itemId, handler)
    end
    for name, reg in pairs(commands) do
        if reg then
            suggest(name, reg)
        end
    end
    for _, entry in pairs(crons) do
        pcall(offerCron, entry)
    end
end
