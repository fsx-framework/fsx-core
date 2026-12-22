-- SPDX-License-Identifier: Apache-2.0
-- FSX client Lua SDK. Load it in a consumer
-- resource's client with
--   client_script '@fsx_core/client/sdk.lua'
-- and start fsx_core before the resource.
--
-- FSX.client.get and FSX.client.on read the local player's own fields that
-- the server pushes: only those named in `[adapter] client_fields`, only
-- after a commit, never another player's; `loaded` and `unloaded` follow
-- the character. FSX.rpc.call calls an RPC that a server resource registered
-- with FSX.rpc.register; FSX.rpc.handle answers this resource's server
-- FSX.rpc.ask. FSX.locale reads this resource's `locales/<lang>.json`. Once
-- this resource stops, no callback or handler of it runs again.

FSX = FSX or {}
FSX.client = FSX.client or {}
FSX.rpc = FSX.rpc or {}

local RESOURCE = GetCurrentResourceName()
local stopped = false
local EVENT = 'fsx_core:client'
local REQUEST = 'fsx_core:client:request'
local RPC = 'fsx_core:rpc'
local REPLY = 'fsx_core:rpc:reply'
local ASK = 'fsx_core:ask'
local ANSWER = 'fsx_core:ask:reply'

local function failure(code, message, retry)
    return { code = code, message = message, retry = retry }
end

local function copy(v)
    if type(v) ~= 'table' then
        return v
    end
    local out = {}
    for k, x in pairs(v) do
        out[k] = copy(x)
    end
    return out
end

-- ------------------------------------------------------------ own fields

-- field name -> value; absent fields are nil
local fields = {}
-- whether a character is loaded, as the last reset said
local loaded = false
-- event -> handler ID -> function
local listeners = { changed = {}, loaded = {}, unloaded = {} }
local nextListener = 0

--- Run every handler of `event` in registration order with `arg`.
local function fire(event, arg)
    if stopped then
        return
    end
    local ids = {}
    for id in pairs(listeners[event]) do
        ids[#ids + 1] = id
    end
    table.sort(ids)
    for _, id in ipairs(ids) do
        local fn = listeners[event][id]
        if fn then
            local ok, problem = pcall(fn, copy(arg))
            if not ok then
                print(('[fsx] client %s handler failed: %s'):format(event, tostring(problem)))
            end
        end
    end
end

local function announce(changed)
    if #changed > 0 then
        fire('changed', changed)
    end
end

--- The character came or went: `loaded`, or `unloaded` with the reason.
local function follow(now, reason)
    if now and not loaded then
        loaded = true
        fire('loaded')
    elseif not now and loaded then
        loaded = false
        fire('unloaded', reason)
    end
end

--- One push from fsx_core: `{ rev, reset, fields, set, reason? }`. With
--- `reset` every field is forgotten first, and `rev` tells whether a
--- character is loaded; each named field takes its value from `set`, or
--- nil when absent there.
RegisterNetEvent(EVENT, function(message)
    if stopped or type(message) ~= 'table' or type(message.fields) ~= 'table' then
        return
    end
    local changed, seen = {}, {}
    if message.reset then
        for name in pairs(fields) do
            seen[name] = true
            changed[#changed + 1] = name
        end
        fields = {}
    end
    local set = type(message.set) == 'table' and message.set or {}
    for _, name in ipairs(message.fields) do
        if type(name) == 'string' then
            fields[name] = set[name]
            if not seen[name] then
                seen[name] = true
                changed[#changed + 1] = name
            end
        end
    end
    announce(changed)
    if message.reset then
        follow(message.rev ~= nil, type(message.reason) == 'string' and message.reason or nil)
    end
end)

--- fsx_core stopped: nothing it pushed is current any more.
AddEventHandler('onClientResourceStop', function(name)
    if name == RESOURCE then
        stopped = true
        return
    end
    if name == 'fsx_core' then
        local changed = {}
        for field in pairs(fields) do
            changed[#changed + 1] = field
        end
        fields = {}
        table.sort(changed)
        announce(changed)
        follow(false, 'stopped')
    end
end)

-- Ask for the current fields now and whenever fsx_core starts again.
TriggerServerEvent(REQUEST)
AddEventHandler('onClientResourceStart', function(name)
    if name == 'fsx_core' then
        TriggerServerEvent(REQUEST)
    end
end)

--- A copy of one of the local player's own fields, or nil: `profile`,
--- `job`, `groups`, `balance`, `accounts`, `status`, `session` or
--- `inventory` (the bag summary with `version` and `items` when the
--- adapter tracks bags), as far as `[adapter] client_fields` names it and
--- a character is loaded.
function FSX.client.get(field)
    if type(field) ~= 'string' then
        return nil
    end
    return copy(fields[field])
end

--- Whether the local player has a loaded character, as fsx_core last said.
function FSX.client.isLoaded()
    return loaded
end

--- `FSX.client.on(event, handler)`: `changed` calls handler(fields) with
--- the names of the fields that changed, after each push; `loaded` calls
--- handler() once a character is loaded (after its fields arrived);
--- `unloaded` calls handler(reason) when it is gone: `logout`, `dropped`,
--- `fenced`, `link`, `stopped` (fsx_core stopped) or nil. Returns an
--- idempotent dispose function, or nil and an error.
function FSX.client.on(event, handler)
    if type(event) ~= 'string' or not listeners[event] then
        return nil, failure('INVALID_ARGUMENT', "the client events are 'changed', 'loaded' and 'unloaded'", 'fix')
    end
    if type(handler) ~= 'function' then
        return nil, failure('INVALID_ARGUMENT', 'handler must be a function', 'fix')
    end
    nextListener = nextListener + 1
    local id = nextListener
    listeners[event][id] = handler
    return function()
        listeners[event][id] = nil
    end
end

-- ------------------------------------------------------------ RPC

local DEFAULT_TIMEOUT_MS = 10000
local MAX_TIMEOUT_MS = 60000
local MAX_BYTES = 64 * 1024
-- request ID -> function(value, err)
local pending = {}
local counter = 0
local PREFIX = RESOURCE:gsub('[^%w_.%-]', '_'):sub(1, 64)

RegisterNetEvent(REPLY, function(id, value, err)
    local done = pending[id]
    if not done then
        return -- another resource's call, or one that timed out
    end
    pending[id] = nil
    if type(err) == 'table' then
        done(nil, err)
    else
        done(value, nil)
    end
end)

--- Run `invoke(cb)` in callback or coroutine form, as the server SDK does.
local function async(invoke, callback)
    if callback ~= nil then
        if type(callback) ~= 'function' then
            return nil, failure('INVALID_ARGUMENT', 'callback must be a function', 'fix')
        end
        invoke(function(value, err)
            if not stopped then
                callback(value, err)
            end
        end)
        return nil, nil
    end
    if not coroutine.isyieldable() then
        return nil, failure('NOT_YIELDABLE', 'pass a callback or call from a coroutine', 'fix')
    end
    local p = promise.new()
    invoke(function(value, err)
        p:resolve({ value, err })
    end)
    local result = Citizen.Await(p)
    return result[1], result[2]
end

--- Call server RPC `name` with `args` (at most 64 KiB as JSON). Returns
--- the handler's value, or nil and `{ code, message, retry }`: OVERLOADED
--- (with `retryAfterMs`) past 10 calls in a burst or 5 per second,
--- UNSUPPORTED for an unknown name, the handler's own error, and
--- OUTCOME_UNKNOWN when no answer came within `timeoutMs` (default 10000,
--- at most 60000): the handler may have run, so check before repeating a
--- change. Waits in a coroutine, or pass a final callback.
function FSX.rpc.call(name, args, timeoutMs, callback)
    if type(name) ~= 'string' or not name:match('^[%w_.:%-]+$') or #name > 64 then
        return async(function(cb)
            SetTimeout(0, function() cb(nil, failure('INVALID_ARGUMENT', 'bad RPC name', 'fix')) end)
        end, callback)
    end
    local ms = math.tointeger(timeoutMs)
    if not ms or ms < 1 then
        ms = DEFAULT_TIMEOUT_MS
    end
    ms = math.min(ms, MAX_TIMEOUT_MS)
    local ok, text = pcall(json.encode, args)
    if not ok or type(text) ~= 'string' or #text > MAX_BYTES then
        return async(function(cb)
            SetTimeout(0, function() cb(nil, failure('INVALID_ARGUMENT', 'the arguments exceed 64 KiB or have no JSON form', 'fix')) end)
        end, callback)
    end
    return async(function(cb)
        counter = counter + 1
        local id = ('%s:%d'):format(PREFIX, counter)
        pending[id] = cb
        SetTimeout(ms, function()
            if pending[id] == cb then
                pending[id] = nil
                cb(nil, failure('OUTCOME_UNKNOWN', 'no answer in time; the handler may have run', 'resolve'))
            end
        end)
        TriggerServerEvent(RPC, id, name, args, ms)
    end, callback)
end

-- name -> handler for this resource's server asks
local handlers = {}

local function answer(id, value, err)
    TriggerServerEvent(ANSWER, id, value, err)
end

--- A server resource of this name asks (FSX.rpc.ask). Only asks for this
--- resource are answered here; a name without a handler is UNSUPPORTED.
RegisterNetEvent(ASK, function(id, resource, name, args)
    if stopped or resource ~= RESOURCE or type(id) ~= 'string' then
        return
    end
    local handler = handlers[name]
    if not handler then
        return answer(id, nil, failure('UNSUPPORTED', 'no client handler for that request', 'fix'))
    end
    CreateThread(function()
        local ok, value, err = xpcall(handler, debug.traceback, args)
        if stopped then
            return
        end
        if not ok then
            print(('[fsx] client handler %s failed: %s'):format(tostring(name), tostring(value)))
            return answer(id, nil, failure('UNAVAILABLE', 'the client handler failed', 'backoff'))
        end
        if value == nil and err ~= nil then
            return answer(id, nil, err)
        end
        local encoded, text = pcall(json.encode, value)
        if not encoded or type(text) ~= 'string' or #text > MAX_BYTES then
            return answer(id, nil, failure('INVALID_ARGUMENT', 'the reply exceeds 64 KiB or has no JSON form', 'fix'))
        end
        answer(id, value, nil)
    end)
end)

--- Built in: the map waypoint for a server command's `coords` argument
--- (`waypoint`), with the ground height where the game knows it (0
--- otherwise). Names starting `fsx:` are reserved.
handlers['fsx:waypoint'] = function()
    local blip = GetFirstBlipInfoId(8)
    if not blip or blip == 0 or not DoesBlipExist(blip) then
        return nil, failure('INVALID_ARGUMENT', 'no waypoint is set', 'fix')
    end
    local c = GetBlipInfoIdCoord(blip)
    local x, y = c.x or c[1], c.y or c[2]
    local z = 0.0
    for _, h in ipairs({ 1000.0, 500.0, 200.0, 100.0, 50.0 }) do
        local found, ground = GetGroundZFor_3dCoord(x + 0.0, y + 0.0, h + 0.0, false)
        if found then
            z = ground
            break
        end
    end
    return { x = x, y = y, z = z }
end

--- Answer this resource's server FSX.rpc.ask for `name`: `handler(args)`
--- runs in a coroutine and returns the reply, or nil and `{ code,
--- message }`; an error in it answers UNAVAILABLE. One handler per name.
--- Returns an idempotent dispose function, or nil and an error.
function FSX.rpc.handle(name, handler)
    if type(name) ~= 'string' or not name:match('^[%w_.:%-]+$') or #name > 64 then
        return nil, failure('INVALID_ARGUMENT', 'name must be 1-64 of A-Z a-z 0-9 _ . : -', 'fix')
    end
    if type(handler) ~= 'function' then
        return nil, failure('INVALID_ARGUMENT', 'handler must be a function', 'fix')
    end
    if handlers[name] then
        return nil, failure('INVALID_ARGUMENT', 'that request has a handler; dispose it first', 'fix')
    end
    handlers[name] = handler
    local disposed = false
    return function()
        if not disposed then
            disposed = true
            if handlers[name] == handler then
                handlers[name] = nil
            end
        end
    end
end

-- ------------------------------------------------------------ locale

-- language -> the parsed `locales/<lang>.json`, or false when missing
local locales = {}

local function strings(lang)
    if locales[lang] == nil then
        local text = LoadResourceFile(RESOURCE, ('locales/%s.json'):format(lang))
        local ok, value = pcall(function() return text and json.decode(text) end)
        locales[lang] = ok and type(value) == 'table' and value or false
    end
    return locales[lang] or nil
end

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

--- The text for `key` in the language of the replicated ConVar
--- `fsx_locale` (`setr fsx_locale de`; default `en`), from this resource's
--- `locales/<lang>.json` (list it in `files`), then English, then the key
--- itself. `{name}` takes `vars.name`; an unknown name stays.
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
