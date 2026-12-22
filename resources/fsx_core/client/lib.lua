-- SPDX-License-Identifier: Apache-2.0
-- FSX client helper library. Load it after the
-- client SDK in a consumer resource:
--   client_script '@fsx_core/client/sdk.lua'
--   client_script '@fsx_core/client/lib.lua'
--
-- Everything is local to the game client and lives under FSX.client: vehicle
-- properties, proximity, streaming, the local state cache with vehicle
-- events, points and zones, raycast, animation, teleport and world drawing.
-- Nothing here runs every frame unless the caller asks for it (a zone's
-- `inside`, a point's `nearby`, `debug` drawing, or the caller's own
-- drawText3D and drawMarker loop). The cache runs one loop every 250 ms
-- while anything uses it (a cache read, an onCache watcher or a vehicle
-- event handler), and stops once nothing has for a few seconds; the
-- zone scheduler runs every 250 ms only while a zone exists and tests only the
-- zones of the grid cell the player stands in. Values read here are local
-- facts for display and gameplay, never authority for the server.

FSX = FSX or {}
FSX.client = FSX.client or {}

local C = FSX.client
local RESOURCE = GetCurrentResourceName()
local stopped = false
local sqrt, floor, abs, rad, sin, cos = math.sqrt, math.floor, math.abs, math.rad, math.sin, math.cos
local tointeger = math.tointeger

local function failure(code, message, retry)
    return { code = code, message = message, retry = retry or 'fix' }
end

--- A vector3 when the runtime has one, otherwise a plain table.
local function vec(x, y, z)
    if vector3 then
        return vector3(x, y, z)
    end
    return { x = x, y = y, z = z }
end

--- x, y, z of a vector3, vector4 or `{ x, y, z }` table, or nil.
local function xyz(c)
    local t = type(c)
    if t ~= 'table' and t ~= 'vector3' and t ~= 'vector4' then
        return nil
    end
    local x, y, z = tonumber(c.x or c[1]), tonumber(c.y or c[2]), tonumber(c.z or c[3])
    if not x or not y or not z or x ~= x or y ~= y or z ~= z then
        return nil
    end
    return x, y, z
end

--- A native's boolean: some answer true, some 1.
local function yes(v)
    return v == true or v == 1
end

--- The first native of `names` this game build has, or nil.
local function pick(...)
    for i = 1, select('#', ...) do
        local fn = _ENV[select(i, ...)]
        if type(fn) == 'function' then
            return fn
        end
    end
    return nil
end

--- Run a caller's callback; an error is printed, never raised.
local function run(what, fn, ...)
    local ok, problem = pcall(fn, ...)
    if not ok then
        print(('[fsx] %s failed: %s'):format(what, tostring(problem)))
    end
end

local function yieldable()
    return coroutine.isyieldable()
end

-- ------------------------------------------------------------ vehicle properties
--
-- One rule: every props value is one the core stores, so a table from
-- getVehicleProps or cleanVehicleProps goes to FSX.vehicles.setProps as it
-- is. Numbers are non-negative integers: health, dirt and fuel are rounded to
-- whole units (a negative health, a burning engine or tank, is kept as 0), a
-- stock mod, livery, roof livery or tint (-1 in the game) is left out, and
-- the model is its unsigned 32-bit hash.

--- The props format version; a table of another version is refused.
local PROPS_VERSION = 1
local MOD_TYPES = 49
-- Toggle mods live outside `mods`: 18 turbo, 20 tyre smoke, 22 xenon.
local TOGGLES = { [17] = true, [18] = true, [19] = true, [20] = true, [21] = true, [22] = true }
local WHEEL_MODS = { [23] = true, [24] = true }

local function int(v, lo, hi)
    local n = tointeger(v)
    if n == nil and type(v) == 'number' and v == floor(v) then
        n = tointeger(floor(v))
    end
    if n == nil or n < lo or n > hi then
        return nil
    end
    return n
end

--- A number rounded to a whole unit and clamped to lo..hi (lo >= 0).
local function whole(v, lo, hi)
    if type(v) ~= 'number' or v ~= v then
        return nil
    end
    return tointeger(math.max(lo, math.min(hi, floor(v + 0.5))))
end

--- A model hash as the unsigned 32-bit integer the core stores; the game's
--- signed form (-2^31..-1) is accepted.
local function modelHash(v)
    local n = int(v, -2147483648, 4294967295)
    return n and n & 0xFFFFFFFF or nil
end

local function bool(v)
    if type(v) == 'boolean' then
        return v
    end
    return nil
end

local function rgb(v)
    if type(v) ~= 'table' then
        return nil
    end
    local r, g, b = int(v[1], 0, 255), int(v[2], 0, 255), int(v[3], 0, 255)
    if not r or not g or not b then
        return nil
    end
    return { r, g, b }
end

local function plateText(v)
    if type(v) ~= 'string' then
        return nil
    end
    local text = v:gsub('^%s+', ''):gsub('%s+$', '')
    if #text < 1 or #text > 8 or not text:match('^[%w ]+$') then
        return nil
    end
    return text
end

--- A sanitized copy of a props table: unknown, out-of-range and mistyped
--- fields are dropped, so applying the result never touches a field the
--- input did not hold validly. Returns nil and an error for a non-table or
--- another format version.
function FSX.client.cleanVehicleProps(props)
    if type(props) ~= 'table' then
        return nil, failure('INVALID_ARGUMENT', 'props must be a table')
    end
    if props.v ~= nil and props.v ~= PROPS_VERSION then
        return nil, failure('INVALID_ARGUMENT', 'unknown props version')
    end
    local out = { v = PROPS_VERSION }
    out.model = modelHash(props.model)
    out.plate = plateText(props.plate)
    out.plateIndex = int(props.plateIndex, 0, 12)
    if type(props.colours) == 'table' then
        local c = {}
        for i = 1, 6 do
            c[i] = int(props.colours[i], 0, 255) or false
        end
        out.colours = c
    end
    out.rgb1, out.rgb2 = rgb(props.rgb1), rgb(props.rgb2)
    if type(props.mods) == 'table' then
        local mods, any = {}, false
        for k, v in pairs(props.mods) do
            local t = int(tonumber(k), 0, MOD_TYPES)
            local m = int(v, 0, 255)
            if t and m and not TOGGLES[t] then
                mods[tostring(t)], any = m, true
            end
        end
        out.mods = any and mods or nil
    end
    out.turbo = bool(props.turbo)
    if type(props.xenon) == 'boolean' then
        out.xenon = props.xenon
    else
        out.xenon = int(props.xenon, 0, 255)
    end
    if props.smoke == false then
        out.smoke = false
    else
        out.smoke = rgb(props.smoke)
    end
    out.livery = int(props.livery, 0, 255)
    out.roofLivery = int(props.roofLivery, 0, 255)
    if type(props.extras) == 'table' then
        local extras, any = {}, false
        for k, v in pairs(props.extras) do
            local id = int(tonumber(k), 0, 20)
            if id and type(v) == 'boolean' then
                extras[tostring(id)], any = v, true
            end
        end
        out.extras = any and extras or nil
    end
    out.neon = int(props.neon, 0, 15)
    out.neonRgb = rgb(props.neonRgb)
    out.tint = int(props.tint, 0, 6)
    out.wheels = int(props.wheels, 0, 12)
    out.customTyres = bool(props.customTyres)
    out.bulletproof = bool(props.bulletproof)
    out.drift = bool(props.drift)
    out.body = whole(props.body, 0, 1000)
    out.engine = whole(props.engine, 0, 1000)
    out.tank = whole(props.tank, 0, 1000)
    out.dirt = whole(props.dirt, 0, 15)
    out.fuel = whole(props.fuel, 0, 1000)
    return out
end

local function isVehicle(vehicle)
    return math.type(vehicle) == 'integer' and vehicle ~= 0 and DoesEntityExist(vehicle) and IsEntityAVehicle(vehicle)
end

local function rgbOf(r, g, b)
    return { r, g, b }
end

--- The vehicle's properties as a compact, versioned table:
--- model, plate, colours, mods, toggles, livery, extras, neon, tint,
--- wheels, tyres, health, dirt and fuel. Fits FSX.vehicles.setProps's
--- 4 KiB with room to spare. Returns nil and an error for no vehicle.
function FSX.client.getVehicleProps(vehicle)
    if not isVehicle(vehicle) then
        return nil, failure('INVALID_ARGUMENT', 'not a vehicle')
    end
    local p = { v = PROPS_VERSION, model = GetEntityModel(vehicle) }
    p.plate = plateText(GetVehicleNumberPlateText(vehicle))
    p.plateIndex = GetVehicleNumberPlateTextIndex(vehicle)
    local primary, secondary = GetVehicleColours(vehicle)
    local pearl, wheel = GetVehicleExtraColours(vehicle)
    local interior = pick('GetVehicleInteriorColor', 'GetVehicleInteriorColour')
    local dashboard = pick('GetVehicleDashboardColor', 'GetVehicleDashboardColour')
    p.colours = {
        primary, secondary, pearl, wheel,
        interior and interior(vehicle) or false, dashboard and dashboard(vehicle) or false,
    }
    if GetIsVehiclePrimaryColourCustom(vehicle) then
        p.rgb1 = rgbOf(GetVehicleCustomPrimaryColour(vehicle))
    end
    if GetIsVehicleSecondaryColourCustom(vehicle) then
        p.rgb2 = rgbOf(GetVehicleCustomSecondaryColour(vehicle))
    end
    local mods = {}
    for t = 0, MOD_TYPES do
        if not TOGGLES[t] then
            local m = GetVehicleMod(vehicle, t)
            if m and m >= 0 then
                mods[tostring(t)] = m
            end
        end
    end
    p.mods = next(mods) and mods or nil
    p.turbo = yes(IsToggleModOn(vehicle, 18))
    local xenonColour = pick('GetVehicleXenonLightsColor', 'GetVehicleXenonLightsColour', 'GetVehicleHeadlightsColour')
    local xenon = IsToggleModOn(vehicle, 22) and xenonColour and xenonColour(vehicle)
    p.xenon = IsToggleModOn(vehicle, 22) and (xenon and xenon >= 0 and xenon <= 255 and xenon or true) or false
    p.smoke = IsToggleModOn(vehicle, 20) and rgbOf(GetVehicleTyreSmokeColor(vehicle)) or false
    p.livery = GetVehicleLivery(vehicle)
    local roof = pick('GetVehicleRoofLivery')
    p.roofLivery = roof and roof(vehicle) or nil
    local extras = {}
    for id = 0, 20 do
        if DoesExtraExist(vehicle, id) then
            extras[tostring(id)] = yes(IsVehicleExtraTurnedOn(vehicle, id))
        end
    end
    p.extras = next(extras) and extras or nil
    local neon = 0
    for side = 0, 3 do
        if IsVehicleNeonLightEnabled(vehicle, side) then
            neon = neon | (1 << side)
        end
    end
    p.neon = neon
    p.neonRgb = rgbOf(GetVehicleNeonLightsColour(vehicle))
    p.tint = GetVehicleWindowTint(vehicle)
    p.wheels = GetVehicleWheelType(vehicle)
    p.customTyres = yes(GetVehicleModVariation(vehicle, 23))
    p.bulletproof = not GetVehicleTyresCanBurst(vehicle)
    local drift = pick('GetDriftTyresEnabled')
    if drift then p.drift = yes(drift(vehicle)) end
    p.body = GetVehicleBodyHealth(vehicle)
    p.engine = GetVehicleEngineHealth(vehicle)
    p.tank = GetVehiclePetrolTankHealth(vehicle)
    p.dirt = GetVehicleDirtLevel(vehicle)
    p.fuel = GetVehicleFuelLevel(vehicle)
    return C.cleanVehicleProps(p)
end

--- Apply a props table: each valid field is set and every missing or
--- invalid one leaves that part of the vehicle as it is. Refuses props
--- of another model. Apply from the entity's owner so it replicates.
--- Returns true, or nil and an error.
function FSX.client.setVehicleProps(vehicle, props)
    if not isVehicle(vehicle) then
        return nil, failure('INVALID_ARGUMENT', 'not a vehicle')
    end
    local p, err = C.cleanVehicleProps(props)
    if not p then
        return nil, err
    end
    if p.model and p.model ~= modelHash(GetEntityModel(vehicle)) then
        return nil, failure('INVALID_ARGUMENT', 'the props are for another model')
    end
    SetVehicleModKit(vehicle, 0)
    if p.plate then SetVehicleNumberPlateText(vehicle, p.plate) end
    if p.plateIndex then SetVehicleNumberPlateTextIndex(vehicle, p.plateIndex) end
    if p.wheels then SetVehicleWheelType(vehicle, p.wheels) end
    local c = p.colours
    if c then
        local primary, secondary = GetVehicleColours(vehicle)
        SetVehicleColours(vehicle, c[1] or primary, c[2] or secondary)
        local pearl, wheel = GetVehicleExtraColours(vehicle)
        SetVehicleExtraColours(vehicle, c[3] or pearl, c[4] or wheel)
        local interior = pick('SetVehicleInteriorColor', 'SetVehicleInteriorColour')
        if c[5] and interior then interior(vehicle, c[5]) end
        local dashboard = pick('SetVehicleDashboardColor', 'SetVehicleDashboardColour')
        if c[6] and dashboard then dashboard(vehicle, c[6]) end
    end
    if p.rgb1 then SetVehicleCustomPrimaryColour(vehicle, p.rgb1[1], p.rgb1[2], p.rgb1[3]) end
    if p.rgb2 then SetVehicleCustomSecondaryColour(vehicle, p.rgb2[1], p.rgb2[2], p.rgb2[3]) end
    local tyres = p.customTyres
    if p.mods then
        for k, m in pairs(p.mods) do
            local t = tonumber(k)
            if WHEEL_MODS[t] then
                SetVehicleMod(vehicle, t, m, tyres == true)
            else
                SetVehicleMod(vehicle, t, m, false)
            end
        end
    end
    if tyres ~= nil and not (p.mods and (p.mods['23'] or p.mods['24'])) then
        SetVehicleMod(vehicle, 23, GetVehicleMod(vehicle, 23), tyres)
    end
    if p.turbo ~= nil then ToggleVehicleMod(vehicle, 18, p.turbo) end
    if p.xenon ~= nil then
        ToggleVehicleMod(vehicle, 22, p.xenon ~= false)
        local xenonColour = pick('SetVehicleXenonLightsColor', 'SetVehicleXenonLightsColour', 'SetVehicleHeadlightsColour')
        if math.type(p.xenon) == 'integer' and xenonColour then xenonColour(vehicle, p.xenon) end
    end
    if p.smoke ~= nil then
        ToggleVehicleMod(vehicle, 20, p.smoke ~= false)
        if p.smoke then SetVehicleTyreSmokeColor(vehicle, p.smoke[1], p.smoke[2], p.smoke[3]) end
    end
    if p.livery then SetVehicleLivery(vehicle, p.livery) end
    local roof = pick('SetVehicleRoofLivery')
    if p.roofLivery and roof then roof(vehicle, p.roofLivery) end
    if p.extras then
        for k, on in pairs(p.extras) do
            local id = tonumber(k)
            if DoesExtraExist(vehicle, id) then
                SetVehicleExtra(vehicle, id, not on) -- the native takes "disable"
            end
        end
    end
    if p.neon then
        for side = 0, 3 do
            SetVehicleNeonLightEnabled(vehicle, side, p.neon & (1 << side) ~= 0)
        end
    end
    if p.neonRgb then SetVehicleNeonLightsColour(vehicle, p.neonRgb[1], p.neonRgb[2], p.neonRgb[3]) end
    if p.tint then SetVehicleWindowTint(vehicle, p.tint) end
    if p.bulletproof ~= nil then SetVehicleTyresCanBurst(vehicle, not p.bulletproof) end
    local drift = pick('SetDriftTyresEnabled')
    if p.drift ~= nil and drift then drift(vehicle, p.drift) end
    if p.body then SetVehicleBodyHealth(vehicle, p.body + 0.0) end
    if p.engine then SetVehicleEngineHealth(vehicle, p.engine + 0.0) end
    if p.tank then SetVehiclePetrolTankHealth(vehicle, p.tank + 0.0) end
    if p.dirt then SetVehicleDirtLevel(vehicle, p.dirt + 0.0) end
    if p.fuel then SetVehicleFuelLevel(vehicle, p.fuel + 0.0) end
    return true
end

-- FSX.vehicles.spawn sends a vehicle's stored props in the replicated
-- entity state `fsx:props` = `{ t = token, p = props }`. The entity's
-- owner applies them once per token, whichever resource's library sees it
-- first (the local `fsx:propsDone` mark is shared by every resource).
if type(AddStateBagChangeHandler) == 'function' then
    AddStateBagChangeHandler('fsx:props', nil, function(bagName, _, value)
        if stopped or type(value) ~= 'table' or type(value.p) ~= 'table' then
            return
        end
        CreateThread(function()
            local entity, deadline = 0, GetGameTimer() + 10000
            while not stopped and GetGameTimer() < deadline do
                entity = GetEntityFromStateBagName(bagName)
                if entity ~= 0 and DoesEntityExist(entity) then
                    break
                end
                entity = 0
                Wait(100)
            end
            if stopped or entity == 0 or NetworkGetEntityOwner(entity) ~= PlayerId() then
                return
            end
            local state = Entity(entity).state
            if state['fsx:propsDone'] == value.t then
                return
            end
            state:set('fsx:propsDone', value.t, false)
            local ok, err = C.setVehicleProps(entity, value.p)
            if not ok then
                print(('[fsx] vehicle props not applied: %s'):format(err and err.message or '?'))
            end
        end)
    end)
end

-- ------------------------------------------------------------ streaming

local DEFAULT_STREAM_MS = 10000

local function hashOf(v)
    if type(v) == 'string' then
        return GetHashKey(v)
    end
    return tointeger(v)
end

-- kind -> { key(asset) -> what to load, valid?, request, loaded, release, result? }
local STREAMS = {
    model = {
        key = hashOf,
        valid = function(h) return IsModelInCdimage(h) and IsModelValid(h) end,
        request = function(h) RequestModel(h) end,
        loaded = function(h) return HasModelLoaded(h) end,
        release = function(h) SetModelAsNoLongerNeeded(h) end,
    },
    animDict = {
        valid = function(d) return DoesAnimDictExist(d) end,
        request = function(d) RequestAnimDict(d) end,
        loaded = function(d) return HasAnimDictLoaded(d) end,
        release = function(d) RemoveAnimDict(d) end,
    },
    animSet = {
        request = function(s) RequestAnimSet(s) end,
        loaded = function(s) return HasAnimSetLoaded(s) end,
        release = function(s) RemoveAnimSet(s) end,
    },
    ptfxAsset = {
        request = function(a) RequestNamedPtfxAsset(a) end,
        loaded = function(a) return HasNamedPtfxAssetLoaded(a) end,
        release = function(a) RemoveNamedPtfxAsset(a) end,
    },
    textureDict = {
        request = function(d) RequestStreamedTextureDict(d, false) end,
        loaded = function(d) return HasStreamedTextureDictLoaded(d) end,
        release = function(d) SetStreamedTextureDictAsNoLongerNeeded(d) end,
    },
    weaponAsset = {
        key = hashOf,
        valid = function(h) return IsWeaponValid(h) end,
        request = function(h) RequestWeaponAsset(h, 31, 0) end,
        loaded = function(h) return HasWeaponAssetLoaded(h) end,
        release = function(h) RemoveWeaponAsset(h) end,
    },
    scaleform = {
        -- The handle is what the request returns; poll and release it.
        start = function(name) return RequestScaleformMovie(name) end,
        loaded = function(_, handle) return HasScaleformMovieLoaded(handle) end,
        release = function(handle) SetScaleformMovieAsNoLongerNeeded(handle) end,
    },
    audioBank = {
        -- Requesting again is how the game reports progress.
        request = function(b) return RequestScriptAudioBank(b, false) end,
        loaded = function(b) return RequestScriptAudioBank(b, false) end,
        release = function(b) ReleaseNamedScriptAudioBank(b) end,
    },
}

--- What `asset` names for `s`: a hash, or a non-empty name; nil otherwise.
local function keyOf(s, asset)
    if s.key then
        return s.key(asset)
    end
    if type(asset) == 'string' and asset ~= '' then
        return asset
    end
    return nil
end

--- Load one streamed asset of `kind`: the model hash, the dict or set
--- name, or the scaleform handle, or nil and an error. In a coroutine.
local function stream(kind, asset, timeoutMs)
    local s = STREAMS[kind]
    local key = keyOf(s, asset)
    if key == nil then
        return nil, failure('INVALID_ARGUMENT', kind .. ' needs a name' .. (s.key and ' or hash' or ''))
    end
    if not yieldable() then
        return nil, failure('NOT_YIELDABLE', 'call from a coroutine (a thread)')
    end
    if s.valid and not s.valid(key) then
        return nil, failure('INVALID_ARGUMENT', ('%s %s does not exist'):format(kind, tostring(asset)))
    end
    local ms = tointeger(timeoutMs)
    if not ms or ms < 1 then
        ms = DEFAULT_STREAM_MS
    end
    local handle = s.start and s.start(key) or key
    if s.request then s.request(key) end
    local deadline = GetGameTimer() + ms
    while not s.loaded(key, handle) do
        if GetGameTimer() >= deadline then
            s.release(handle)
            return nil, failure('DEADLINE_EXCEEDED', ('%s %s did not load in %d ms'):format(kind, tostring(asset), ms), 'backoff')
        end
        Wait(0)
    end
    return handle
end

function FSX.client.requestModel(model, timeoutMs) return stream('model', model, timeoutMs) end
function FSX.client.requestAnimDict(dict, timeoutMs) return stream('animDict', dict, timeoutMs) end
function FSX.client.requestAnimSet(set, timeoutMs) return stream('animSet', set, timeoutMs) end
function FSX.client.requestPtfxAsset(asset, timeoutMs) return stream('ptfxAsset', asset, timeoutMs) end
function FSX.client.requestTextureDict(dict, timeoutMs) return stream('textureDict', dict, timeoutMs) end
function FSX.client.requestWeaponAsset(weapon, timeoutMs) return stream('weaponAsset', weapon, timeoutMs) end
function FSX.client.requestScaleform(name, timeoutMs) return stream('scaleform', name, timeoutMs) end
function FSX.client.requestAudioBank(bank, timeoutMs) return stream('audioBank', bank, timeoutMs) end

--- Release what a request loaded: `kind` is model, animDict, animSet,
--- ptfxAsset, textureDict, weaponAsset, scaleform (pass the handle) or
--- audioBank. Returns true, or false for an unknown kind.
function FSX.client.release(kind, asset)
    local s = STREAMS[kind]
    local key = s and (kind == 'scaleform' and tointeger(asset) or keyOf(s, asset))
    if not key then
        return false
    end
    s.release(key)
    return true
end

-- ------------------------------------------------------------ cache and vehicle events

local CACHE_MS = 250
-- Loop turns without a cache read, while nothing watches, before it stops.
local CACHE_IDLE_TURNS = 8
local CACHE_KEYS = { ped = true, playerId = true, serverId = true, coords = true, vehicle = true, seat = true, weapon = true, mounted = true }
local VEHICLE_EVENTS = { enteringVehicle = true, enteredVehicle = true, leftVehicle = true }
local state = { vehicle = false, seat = false, weapon = false, mounted = false }
-- key or event -> id -> function
local watchers = {}
local nextWatcher = 0
-- Live watchers of every key and event, and the loop's state: running,
-- and whether the cache was read since its last turn.
local listening = 0
local looping = false
local touched = false
local unarmed
local refresh

--- Run the cache loop, catching up first when it was stopped: while it
--- was stopped nothing watched, so catching up tells no one, exactly as
--- the turns it skipped would have told no one.
local function wake()
    touched = true
    if looping or stopped then
        return
    end
    looping = true
    refresh()
    CreateThread(function()
        local idle = 0
        while not stopped do
            Wait(CACHE_MS)
            if touched or listening > 0 then
                idle = 0
            else
                idle = idle + 1
            end
            touched = false
            if idle >= CACHE_IDLE_TURNS then
                break
            end
            refresh()
        end
        looping = false
    end)
end

local function watch(key, fn)
    wake()
    nextWatcher = nextWatcher + 1
    local id = nextWatcher
    watchers[key] = watchers[key] or {}
    watchers[key][id] = fn
    listening = listening + 1
    return function()
        if watchers[key] and watchers[key][id] then
            watchers[key][id] = nil
            listening = listening - 1
        end
    end
end

local function tell(key, ...)
    local list = watchers[key]
    if stopped or not list then
        return
    end
    local ids = {}
    for id in pairs(list) do ids[#ids + 1] = id end
    table.sort(ids)
    for _, id in ipairs(ids) do
        local fn = list[id]
        if fn then run('cache ' .. key, fn, ...) end
    end
end

local function put(key, value)
    local old = state[key]
    if old ~= value then
        state[key] = value
        tell(key, value, old)
    end
end

local function netIdOf(entity)
    if entity and entity ~= 0 and NetworkGetEntityIsNetworked(entity) then
        return NetworkGetNetworkIdFromEntity(entity)
    end
    return nil
end

--- The seat `ped` holds in `vehicle`, checking the last known seat first.
local function seatOf(vehicle, ped, last)
    if last and GetPedInVehicleSeat(vehicle, last) == ped then
        return last
    end
    local seats = GetVehicleModelNumberOfSeats(GetEntityModel(vehicle))
    for seat = -1, (seats or 1) - 2 do
        if GetPedInVehicleSeat(vehicle, seat) == ped then
            return seat
        end
    end
    return false
end

--- One cache update: identities, vehicle and seat, weapon, mount, and the
--- vehicle events.
function refresh()
    local ped = PlayerPedId()
    put('ped', ped)
    local id = PlayerId()
    put('playerId', id)
    put('serverId', GetPlayerServerId(id))
    local trying = GetVehiclePedIsTryingToEnter(ped)
    if trying ~= 0 and trying ~= state.entering then
        state.entering = trying
        tell('enteringVehicle', { vehicle = trying, seat = GetSeatPedIsTryingToEnter(ped), netId = netIdOf(trying) })
    elseif trying == 0 then
        state.entering = nil
    end
    local vehicle = GetVehiclePedIsIn(ped, false)
    if vehicle == 0 then vehicle = false end
    local old = state.vehicle
    local seat = vehicle and seatOf(vehicle, ped, state.seat) or false
    if old ~= vehicle then
        if old then
            tell('leftVehicle', { vehicle = old, seat = state.seat, netId = state.netId })
        end
        state.netId = vehicle and netIdOf(vehicle) or nil
        put('vehicle', vehicle)
        put('seat', seat)
        if vehicle then
            tell('enteredVehicle', { vehicle = vehicle, seat = seat, netId = state.netId })
        end
    else
        put('seat', seat)
    end
    unarmed = unarmed or GetHashKey('WEAPON_UNARMED')
    local weapon = GetSelectedPedWeapon(ped)
    put('weapon', (weapon ~= 0 and weapon ~= unarmed) and weapon or false)
    put('mounted', IsPedOnMount(ped) and GetMount(ped) or false)
end

--- The local state cache (read-only): `ped`, `playerId`, `serverId`,
--- `vehicle` (or false), `seat` (-1 driver, or false), `weapon` (hash, or
--- false unarmed), `mounted` (or false), and `coords`, read on demand.
C.cache = setmetatable({}, {
    __index = function(_, key)
        if key == 'coords' then
            return GetEntityCoords(looping and state.ped or PlayerPedId())
        end
        if CACHE_KEYS[key] then
            wake()
            return state[key]
        end
        return nil
    end,
    __newindex = function()
        error('FSX.client.cache is read-only', 2)
    end,
})

--- Call `fn(value, old)` whenever cache `key` changes. Returns an
--- idempotent dispose function, or nil and an error.
function FSX.client.onCache(key, fn)
    if not CACHE_KEYS[key] or key == 'coords' then
        return nil, failure('INVALID_ARGUMENT', 'key must be ped, playerId, serverId, vehicle, seat, weapon or mounted')
    end
    if type(fn) ~= 'function' then
        return nil, failure('INVALID_ARGUMENT', 'handler must be a function')
    end
    return watch(key, fn)
end

-- The vehicle events join FSX.client.on (client/sdk.lua) when both are
-- loaded: `enteringVehicle`, `enteredVehicle` and `leftVehicle` call
-- handler({ vehicle, seat, netId }).
local sdkOn = C.on
function FSX.client.on(event, handler)
    if VEHICLE_EVENTS[event] then
        if type(handler) ~= 'function' then
            return nil, failure('INVALID_ARGUMENT', 'handler must be a function')
        end
        return watch(event, handler)
    end
    if sdkOn then
        return sdkOn(event, handler)
    end
    return nil, failure('INVALID_ARGUMENT', "the library's events are 'enteringVehicle', 'enteredVehicle' and 'leftVehicle'")
end

-- No loop until something uses the cache (`wake`).

-- ------------------------------------------------------------ proximity

local function origin(coords)
    local x, y, z = xyz(coords)
    if x then
        return x, y, z
    end
    return xyz(C.cache.coords)
end

local function limit(maxDistance, default)
    local d = tonumber(maxDistance)
    if not d or d < 0 or d ~= d then
        d = default
    end
    return d * d
end

local function filterOf(options)
    return type(options) == 'table' and type(options.filter) == 'function' and options.filter or nil
end

--- Entities of `pool` within reach of `coords`, closest first, as `{
--- entity, coords, distance }`; `skip(entity)` leaves one out.
local function scan(pool, coords, maxDistance, default, options, skip, first)
    local x, y, z = origin(coords)
    local reach = limit(maxDistance, default)
    local accept = filterOf(options)
    local out, best, bestD = {}, nil, nil
    for _, entity in ipairs(GetGamePool(pool)) do
        if not (skip and skip(entity)) then
            local ex, ey, ez = xyz(GetEntityCoords(entity))
            if ex then
                local dx, dy, dz = ex - x, ey - y, ez - z
                local d = dx * dx + dy * dy + dz * dz
                if d <= reach and (not accept or accept(entity)) then
                    if first then
                        if not bestD or d < bestD then best, bestD = entity, d end
                    else
                        out[#out + 1] = { entity = entity, coords = vec(ex, ey, ez), distance = sqrt(d) }
                    end
                end
            end
        end
    end
    if first then
        return best, bestD and sqrt(bestD) or nil
    end
    table.sort(out, function(a, b) return a.distance < b.distance end)
    return out
end

local function players(coords, maxDistance, default, options, first)
    local x, y, z = origin(coords)
    local reach = limit(maxDistance, default)
    local accept = filterOf(options)
    local includeSelf = type(options) == 'table' and options.includeSelf == true
    local me = PlayerId()
    local out, best = {}, nil
    for _, id in ipairs(GetActivePlayers()) do
        if includeSelf or id ~= me then
            local ped = GetPlayerPed(id)
            local px, py, pz = xyz(GetEntityCoords(ped))
            if px then
                local dx, dy, dz = px - x, py - y, pz - z
                local d = dx * dx + dy * dy + dz * dz
                if d <= reach and (not accept or accept(id, ped)) then
                    local e = { id = id, serverId = GetPlayerServerId(id), ped = ped, coords = vec(px, py, pz), distance = d }
                    if first then
                        if not best or d < best.distance then best = e end
                    else
                        out[#out + 1] = e
                    end
                end
            end
        end
    end
    if first then
        if not best then return nil end
        return best.id, best.ped, sqrt(best.distance)
    end
    for _, e in ipairs(out) do e.distance = sqrt(e.distance) end
    table.sort(out, function(a, b) return a.distance < b.distance end)
    return out
end

local function isPlayerPed(ped)
    return IsPedAPlayer(ped)
end

local function ownVehicle(options)
    local own = C.cache.vehicle -- current even while the loop sleeps
    if type(options) == 'table' and options.includeOwn then
        return nil
    end
    return function(entity) return entity == own end
end

--- The closest other player within `maxDistance` (default unlimited) of
--- `coords` (default the local player): `playerId, ped, distance`, or nil.
--- options: `includeSelf`, `filter(playerId, ped)`.
function FSX.client.getClosestPlayer(coords, maxDistance, options)
    return players(coords, maxDistance, math.huge, options, true)
end

--- Other players within `maxDistance` (default 10), closest first, as
--- `{ id, serverId, ped, coords, distance }`.
function FSX.client.getNearbyPlayers(coords, maxDistance, options)
    return players(coords, maxDistance, 10, options, false)
end

--- The closest vehicle (not the one the local player sits in unless
--- `includeOwn`): `vehicle, distance`, or nil. options: `filter(vehicle)`.
function FSX.client.getClosestVehicle(coords, maxDistance, options)
    return scan('CVehicle', coords, maxDistance, math.huge, options, ownVehicle(options), true)
end

--- Vehicles within `maxDistance` (default 10), closest first.
function FSX.client.getNearbyVehicles(coords, maxDistance, options)
    return scan('CVehicle', coords, maxDistance, 10, options, ownVehicle(options), false)
end

--- The closest ped that is not a player's (unless `includePlayers`).
function FSX.client.getClosestPed(coords, maxDistance, options)
    local skip = not (type(options) == 'table' and options.includePlayers) and isPlayerPed or nil
    return scan('CPed', coords, maxDistance, math.huge, options, skip, true)
end

--- Peds within `maxDistance` (default 10), closest first.
function FSX.client.getNearbyPeds(coords, maxDistance, options)
    local skip = not (type(options) == 'table' and options.includePlayers) and isPlayerPed or nil
    return scan('CPed', coords, maxDistance, 10, options, skip, false)
end

--- The closest object: `object, distance`, or nil.
function FSX.client.getClosestObject(coords, maxDistance, options)
    return scan('CObject', coords, maxDistance, math.huge, options, nil, true)
end

--- Objects within `maxDistance` (default 10), closest first.
function FSX.client.getNearbyObjects(coords, maxDistance, options)
    return scan('CObject', coords, maxDistance, 10, options, nil, false)
end

-- ------------------------------------------------------------ points and zones

local ZONE_MS = 250
local CELL = 64.0
local MAX_CELLS = 4096
-- cell key -> list of zones whose bounds touch the cell
local grid = {}
-- id -> zone
local zones = {}
local zoneCount = 0
-- zone -> true while the player is inside
local inside = {}
local debugCount = 0
local nextZone = 0
local scheduling = false
local framing = false
local stats = { zones = 0, checked = 0, cells = 0 }

local function cellKey(cx, cy)
    return (cx + 32768) * 65536 + (cy + 32768)
end

local function cellsOf(z)
    local x0, x1 = floor(z.minX / CELL), floor(z.maxX / CELL)
    local y0, y1 = floor(z.minY / CELL), floor(z.maxY / CELL)
    if (x1 - x0 + 1) * (y1 - y0 + 1) > MAX_CELLS then
        return nil
    end
    local keys = {}
    for cx = x0, x1 do
        for cy = y0, y1 do
            keys[#keys + 1] = cellKey(cx, cy)
        end
    end
    return keys
end

--- Geometry: whether x, y, z lies in the zone (pure; no natives).
local CONTAINS = {
    sphere = function(z, x, y, h)
        local dx, dy, dz = x - z.cx, y - z.cy, h - z.cz
        return dx * dx + dy * dy + dz * dz <= z.r2
    end,
    box = function(z, x, y, h)
        local dx, dy = x - z.cx, y - z.cy
        local lx = dx * z.cos + dy * z.sin
        local ly = -dx * z.sin + dy * z.cos
        return abs(lx) <= z.hx and abs(ly) <= z.hy and abs(h - z.cz) <= z.hz
    end,
    poly = function(z, x, y, h)
        if h < z.minZ or h > z.maxZ or x < z.minX or x > z.maxX or y < z.minY or y > z.maxY then
            return false
        end
        local xs, ys, n, odd = z.xs, z.ys, z.n, false
        local j = n
        for i = 1, n do
            local yi, yj = ys[i], ys[j]
            if (yi > y) ~= (yj > y) and x < (xs[j] - xs[i]) * (y - yi) / (yj - yi) + xs[i] then
                odd = not odd
            end
            j = i
        end
        return odd
    end,
}

local function distanceTo(z, x, y, h)
    local dx, dy, dz = x - z.cx, y - z.cy, h - z.cz
    return sqrt(dx * dx + dy * dy + dz * dz)
end

local function needsFrame()
    if debugCount > 0 then return true end
    for z in pairs(inside) do
        if z.frame then return true end
    end
    return false
end

local function playerXYZ()
    return xyz(GetEntityCoords(PlayerPedId()))
end

local drawZone

local function frameLoop()
    if framing then return end
    framing = true
    CreateThread(function()
        while not stopped and needsFrame() do
            local x, y, h = playerXYZ()
            for z in pairs(inside) do
                if z.frame and zones[z.id] then
                    if z.kind == 'point' then z.handle.currentDistance = distanceTo(z, x, y, h) end
                    run('zone inside', z.frame, z.handle)
                end
            end
            for _, z in pairs(zones) do
                if z.debug then drawZone(z) end
            end
            Wait(0)
        end
        framing = false
    end)
end

local function enter(z)
    inside[z] = true
    z.handle.inside = true
    if z.onEnter then run('zone onEnter', z.onEnter, z.handle) end
end

local function leave(z)
    inside[z] = nil
    z.handle.inside = false
    if z.onExit then run('zone onExit', z.onExit, z.handle) end
end

--- One scheduler step at x, y, z: test only the zones of the player's
--- cell; zones the player was inside but whose cell he left are exited.
local function step(x, y, h)
    local list = grid[cellKey(floor(x / CELL), floor(y / CELL))]
    -- A callback may add or remove zones: walk copies.
    local candidates = list and table.move(list, 1, #list, 1, {}) or {}
    local here, gone = {}, {}
    for _, z in ipairs(candidates) do
        here[z] = true
    end
    for z in pairs(inside) do
        if not here[z] then gone[#gone + 1] = z end
    end
    table.sort(gone, function(a, b) return a.id < b.id end)
    for _, z in ipairs(gone) do
        if inside[z] then leave(z) end
    end
    for _, z in ipairs(candidates) do
        if zones[z.id] == z then
            local now = z.test(z, x, y, h)
            if z.kind == 'point' then z.handle.currentDistance = distanceTo(z, x, y, h) end
            if now and not inside[z] then
                enter(z)
            elseif not now and inside[z] then
                leave(z)
            end
        end
    end
    stats.checked = #candidates
end

local function schedule()
    if scheduling then return end
    scheduling = true
    CreateThread(function()
        while not stopped and zoneCount > 0 do
            local x, y, h = playerXYZ()
            if x then
                step(x, y, h)
                if needsFrame() then frameLoop() end
            end
            Wait(ZONE_MS)
        end
        scheduling = false
    end)
end

local function unlink(z)
    if not zones[z.id] then return end
    zones[z.id] = nil
    zoneCount = zoneCount - 1
    stats.zones = zoneCount
    if z.debug then debugCount = debugCount - 1 end
    for _, key in ipairs(z.cells) do
        local list = grid[key]
        for i = #list, 1, -1 do
            if list[i] == z then table.remove(list, i) end
        end
        if #list == 0 then
            grid[key] = nil
            stats.cells = stats.cells - 1
        end
    end
    if inside[z] then leave(z) end
end

--- Register a zone built by a kind constructor: callbacks, debug, grid
--- cells. Returns the remove function and the zone's handle.
local function add(z, o)
    if o.onEnter ~= nil and type(o.onEnter) ~= 'function' or o.onExit ~= nil and type(o.onExit) ~= 'function'
        or o.inside ~= nil and type(o.inside) ~= 'function' or o.nearby ~= nil and type(o.nearby) ~= 'function' then
        return nil, failure('INVALID_ARGUMENT', 'onEnter, onExit, inside and nearby must be functions')
    end
    z.cells = cellsOf(z)
    if not z.cells then
        return nil, failure('INVALID_ARGUMENT', 'the zone is too large')
    end
    nextZone = nextZone + 1
    z.id = nextZone
    z.test = CONTAINS[z.shape]
    z.onEnter, z.onExit, z.frame = o.onEnter, o.onExit, o.inside or o.nearby
    z.debug = o.debug == true
    z.handle = {
        id = z.id, kind = z.kind, data = o.data, inside = false,
        coords = vec(z.cx, z.cy, z.cz),
        contains = function(_, coords)
            local x, y, h = xyz(coords)
            return x ~= nil and z.test(z, x, y, h)
        end,
    }
    z.handle.remove = function() unlink(z) end
    zones[z.id] = z
    zoneCount = zoneCount + 1
    stats.zones = zoneCount
    if z.debug then debugCount = debugCount + 1 end
    for _, key in ipairs(z.cells) do
        if not grid[key] then
            grid[key] = {}
            stats.cells = stats.cells + 1
        end
        local list = grid[key]
        list[#list + 1] = z
    end
    schedule()
    if z.debug then frameLoop() end
    return z.handle.remove, z.handle
end

local function sphereZone(kind, x, y, h, r)
    return {
        kind = kind, shape = 'sphere', cx = x, cy = y, cz = h, r2 = r * r,
        minX = x - r, maxX = x + r, minY = y - r, maxY = y + r, radius = r,
    }
end

local function positive(v)
    local n = tonumber(v)
    return n and n > 0 and n == n and n or nil
end

--- A point: `{ coords, distance, onEnter?, onExit?, nearby?, debug?, data? }`.
--- `nearby(point)` runs every frame while within `distance`, with
--- `point.currentDistance`. Returns the remove function and the handle.
function FSX.client.addPoint(o)
    if type(o) ~= 'table' then return nil, failure('INVALID_ARGUMENT', 'options must be a table') end
    local x, y, h = xyz(o.coords)
    local r = positive(o.distance)
    if not x or not r then return nil, failure('INVALID_ARGUMENT', 'coords and a positive distance are required') end
    return add(sphereZone('point', x, y, h, r), o)
end

--- A sphere zone: `{ coords, radius, onEnter?, onExit?, inside?, debug?, data? }`.
function FSX.client.addSphereZone(o)
    if type(o) ~= 'table' then return nil, failure('INVALID_ARGUMENT', 'options must be a table') end
    local x, y, h = xyz(o.coords)
    local r = positive(o.radius)
    if not x or not r then return nil, failure('INVALID_ARGUMENT', 'coords and a positive radius are required') end
    return add(sphereZone('sphere', x, y, h, r), o)
end

--- A box zone: `{ coords, size = { x, y, z }, rotation? (degrees about
--- z), onEnter?, onExit?, inside?, debug?, data? }`.
function FSX.client.addBoxZone(o)
    if type(o) ~= 'table' then return nil, failure('INVALID_ARGUMENT', 'options must be a table') end
    local x, y, h = xyz(o.coords)
    local sx, sy, sz = xyz(o.size)
    if not x or not sx or not positive(sx) or not positive(sy) or not positive(sz) then
        return nil, failure('INVALID_ARGUMENT', 'coords and a positive size are required')
    end
    local a = rad(tonumber(o.rotation) or 0)
    local c, s = cos(a), sin(a)
    local hx, hy = sx / 2, sy / 2
    local ex, ey = abs(hx * c) + abs(hy * s), abs(hx * s) + abs(hy * c)
    return add({
        kind = 'box', shape = 'box', cx = x, cy = y, cz = h, cos = c, sin = s, hx = hx, hy = hy, hz = sz / 2,
        minX = x - ex, maxX = x + ex, minY = y - ey, maxY = y + ey,
    }, o)
end

--- A polygon zone: `{ points = { vec, ... } (at least 3), thickness?
--- (default 4, centred on the points' mean height), onEnter?, onExit?,
--- inside?, debug?, data? }`.
function FSX.client.addPolyZone(o)
    if type(o) ~= 'table' or type(o.points) ~= 'table' or #o.points < 3 then
        return nil, failure('INVALID_ARGUMENT', 'points needs at least 3 coordinates')
    end
    local xs, ys, sum = {}, {}, 0
    local z = { kind = 'poly', shape = 'poly', minX = math.huge, maxX = -math.huge, minY = math.huge, maxY = -math.huge }
    for i, p in ipairs(o.points) do
        local x, y, h = xyz(p)
        if not x then return nil, failure('INVALID_ARGUMENT', 'every point needs x, y and z') end
        xs[i], ys[i], sum = x, y, sum + h
        z.minX, z.maxX = math.min(z.minX, x), math.max(z.maxX, x)
        z.minY, z.maxY = math.min(z.minY, y), math.max(z.maxY, y)
    end
    local thickness = o.thickness == nil and 4 or positive(o.thickness)
    if not thickness then return nil, failure('INVALID_ARGUMENT', 'thickness must be positive') end
    z.xs, z.ys, z.n = xs, ys, #xs
    z.cx, z.cy, z.cz = (z.minX + z.maxX) / 2, (z.minY + z.maxY) / 2, sum / #xs
    z.minZ, z.maxZ = z.cz - thickness / 2, z.cz + thickness / 2
    return add(z, o)
end

--- Diagnostics: `{ zones, cells, checked }`, checked being the zones the
--- last scheduler step tested.
function FSX.client.zoneStats()
    return { zones = stats.zones, cells = stats.cells, checked = stats.checked }
end

local DEBUG_RGBA = { 40, 160, 255, 80 }

local function line(a, b)
    DrawLine(a[1], a[2], a[3], b[1], b[2], b[3], 40, 160, 255, 220)
end

local function wall(a, b, low, high)
    local r, g, bl, al = table.unpack(DEBUG_RGBA)
    DrawPoly(a[1], a[2], low, b[1], b[2], low, b[1], b[2], high, r, g, bl, al)
    DrawPoly(b[1], b[2], high, a[1], a[2], high, a[1], a[2], low, r, g, bl, al)
    DrawPoly(b[1], b[2], low, a[1], a[2], low, a[1], a[2], high, r, g, bl, al)
    DrawPoly(a[1], a[2], high, b[1], b[2], high, b[1], b[2], low, r, g, bl, al)
    line({ a[1], a[2], low }, { b[1], b[2], low })
    line({ a[1], a[2], high }, { b[1], b[2], high })
end

--- Draw a zone's outline (debug).
drawZone = function(z)
    if z.shape == 'sphere' then
        local d = sqrt(z.r2) * 2
        local r, g, b, a = table.unpack(DEBUG_RGBA)
        DrawMarker(28, z.cx + 0.0, z.cy + 0.0, z.cz + 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, d / 2, d / 2, d / 2, r, g, b, a, false, false, 2, false, nil, nil, false)
        return
    end
    local corners, low, high = {}, nil, nil
    if z.shape == 'box' then
        low, high = z.cz - z.hz, z.cz + z.hz
        for i, s in ipairs({ { 1, 1 }, { -1, 1 }, { -1, -1 }, { 1, -1 } }) do
            local lx, ly = s[1] * z.hx, s[2] * z.hy
            corners[i] = { z.cx + lx * z.cos - ly * z.sin, z.cy + lx * z.sin + ly * z.cos }
        end
    else
        low, high = z.minZ, z.maxZ
        for i = 1, z.n do corners[i] = { z.xs[i], z.ys[i] } end
    end
    for i = 1, #corners do
        wall(corners[i], corners[i % #corners + 1], low, high)
    end
end

-- ------------------------------------------------------------ raycast, animation, teleport

--- Cast a ray from the gameplay camera `distance` metres (default 10)
--- along its view, with shape-test `flags` (default 511, everything),
--- ignoring the local ped. In a coroutine. Returns `hit, entity, coords,
--- normal, material`, or nil and an error.
function FSX.client.raycastFromCamera(flags, distance)
    if not yieldable() then
        return nil, failure('NOT_YIELDABLE', 'call from a coroutine (a thread)')
    end
    local reach = tonumber(distance) or 10.0
    local cx, cy, cz = xyz(GetGameplayCamCoord())
    local rx, _, rz = xyz(GetGameplayCamRot(2))
    local pitch, yaw = rad(rx), rad(rz)
    local k = abs(cos(pitch))
    local tx, ty, tz = cx - sin(yaw) * k * reach, cy + cos(yaw) * k * reach, cz + sin(pitch) * reach
    local probe = StartShapeTestLosProbe(cx, cy, cz, tx, ty, tz, tointeger(flags) or 511, PlayerPedId(), 4)
    local deadline = GetGameTimer() + 1000
    while true do
        local status, hit, coords, normal, material, entity = GetShapeTestResultIncludingMaterial(probe)
        if status ~= 1 then
            return hit == 1 or hit == true, entity, coords, normal, material
        end
        if GetGameTimer() >= deadline then
            return nil, failure('DEADLINE_EXCEEDED', 'the ray did not finish', 'backoff')
        end
        Wait(0)
    end
end

--- Load `dict`, play `clip` on the local ped (or `options.ped`), wait for
--- it to end (unless `options.wait == false`) and release the dict. In a
--- coroutine. options: ped, blendIn (8), blendOut (-8), duration (-1:
--- the clip's length), flag (0), rate (0), timeoutMs (dict load).
--- Returns true, or nil and an error.
function FSX.client.playAnim(dict, clip, options)
    local o = type(options) == 'table' and options or {}
    if type(clip) ~= 'string' or clip == '' then
        return nil, failure('INVALID_ARGUMENT', 'clip must be a name')
    end
    local loaded, err = C.requestAnimDict(dict, o.timeoutMs)
    if not loaded then
        return nil, err
    end
    local ped = tointeger(o.ped) or PlayerPedId()
    local duration = tointeger(o.duration) or -1
    TaskPlayAnim(ped, dict, clip, tonumber(o.blendIn) or 8.0, tonumber(o.blendOut) or -8.0, duration,
        tointeger(o.flag) or 0, tonumber(o.rate) or 0.0, false, false, false)
    if o.wait ~= false then
        local start = GetGameTimer()
        -- Wait for it to start (at most 1 s), then for it to end.
        while not IsEntityPlayingAnim(ped, dict, clip, 3) and GetGameTimer() - start < 1000 do
            Wait(0)
        end
        while IsEntityPlayingAnim(ped, dict, clip, 3) and not (duration > 0 and GetGameTimer() - start >= duration) do
            Wait(50)
        end
    end
    RemoveAnimDict(dict)
    return true
end

local GROUND_PROBES = { 1000.0, 800.0, 600.0, 400.0, 200.0, 100.0, 50.0, 25.0, 0.0 }

--- Move the local player (with the vehicle he drives) to `coords`, facing
--- `heading`: fade out, freeze, load collision, find the ground (unless
--- `options.ground == false`), unfreeze, fade in. In a coroutine.
--- options: fade (ms, default 500; 0 for none), ground, timeoutMs (5000).
--- Returns the final coords, or nil and an error.
function FSX.client.teleport(coords, heading, options)
    local x, y, h = xyz(coords)
    if not x then return nil, failure('INVALID_ARGUMENT', 'coords must have x, y and z') end
    if not yieldable() then return nil, failure('NOT_YIELDABLE', 'call from a coroutine (a thread)') end
    local o = type(options) == 'table' and options or {}
    local fade = tointeger(o.fade) or 500
    local deadline = GetGameTimer() + (tointeger(o.timeoutMs) or 5000)
    local ped = PlayerPedId()
    local entity = ped
    local vehicle = GetVehiclePedIsIn(ped, false)
    if vehicle ~= 0 and GetPedInVehicleSeat(vehicle, -1) == ped then entity = vehicle end
    if fade > 0 then
        DoScreenFadeOut(fade)
        while not IsScreenFadedOut() and GetGameTimer() < deadline do Wait(0) end
    end
    FreezeEntityPosition(entity, true)
    local function place(z)
        RequestCollisionAtCoord(x + 0.0, y + 0.0, z + 0.0)
        SetEntityCoordsNoOffset(entity, x + 0.0, y + 0.0, z + 0.0, false, false, false)
    end
    place(h)
    if heading then SetEntityHeading(entity, tonumber(heading) + 0.0) end
    while not HasCollisionLoadedAroundEntity(entity) and GetGameTimer() < deadline do
        RequestCollisionAtCoord(x + 0.0, y + 0.0, h + 0.0)
        Wait(0)
    end
    if o.ground ~= false then
        local found, gz = GetGroundZFor_3dCoord(x + 0.0, y + 0.0, h + 0.0, false)
        local i = 1
        while not found and i <= #GROUND_PROBES and GetGameTimer() < deadline do
            place(GROUND_PROBES[i])
            Wait(0)
            found, gz = GetGroundZFor_3dCoord(x + 0.0, y + 0.0, GROUND_PROBES[i] + 0.0, false)
            i = i + 1
        end
        if found then h = gz end
        place(h)
    end
    FreezeEntityPosition(entity, false)
    if fade > 0 then DoScreenFadeIn(fade) end
    return vec(x, y, h)
end

-- ------------------------------------------------------------ world drawing

-- blip -> true for blips this resource made
local blips = {}

--- A map blip at `coords` or on `entity`: `{ coords | entity, sprite?,
--- colour?, scale?, name?, shortRange?, route?, routeColour?, display? }`.
--- Returns the blip, or nil and an error. Removed when this resource stops.
function FSX.client.addBlip(o)
    if type(o) ~= 'table' then return nil, failure('INVALID_ARGUMENT', 'options must be a table') end
    local blip
    if tointeger(o.entity) and DoesEntityExist(o.entity) then
        blip = AddBlipForEntity(o.entity)
    else
        local x, y, h = xyz(o.coords)
        if not x then return nil, failure('INVALID_ARGUMENT', 'coords or an existing entity is required') end
        blip = AddBlipForCoord(x + 0.0, y + 0.0, h + 0.0)
    end
    if not blip or blip == 0 then return nil, failure('UNAVAILABLE', 'the game made no blip', 'backoff') end
    if tointeger(o.sprite) then SetBlipSprite(blip, o.sprite) end
    if tointeger(o.colour) then SetBlipColour(blip, o.colour) end
    if tonumber(o.scale) then SetBlipScale(blip, o.scale + 0.0) end
    if tointeger(o.display) then SetBlipDisplay(blip, o.display) end
    SetBlipAsShortRange(blip, o.shortRange ~= false)
    if type(o.name) == 'string' then
        BeginTextCommandSetBlipName('STRING')
        AddTextComponentSubstringPlayerName(o.name)
        EndTextCommandSetBlipName(blip)
    end
    if o.route then
        SetBlipRoute(blip, true)
        if tointeger(o.routeColour) then SetBlipRouteColour(blip, o.routeColour) end
    end
    blips[blip] = true
    return blip
end

--- Remove a blip. Returns whether it existed.
function FSX.client.removeBlip(blip)
    blips[blip] = nil
    if tointeger(blip) and DoesBlipExist(blip) then
        RemoveBlip(blip)
        return true
    end
    return false
end

--- Draw `text` at world `coords` this frame (call it every frame).
--- options: scale (0.35), font (4), colour ({ 255, 255, 255, 215 }),
--- outline (true).
function FSX.client.drawText3D(coords, text, options)
    local x, y, h = xyz(coords)
    if not x or type(text) ~= 'string' then return false end
    local o = type(options) == 'table' and options or {}
    local colour = type(o.colour) == 'table' and o.colour or { 255, 255, 255, 215 }
    local scale = tonumber(o.scale) or 0.35
    SetTextScale(scale, scale)
    SetTextFont(tointeger(o.font) or 4)
    SetTextColour(colour[1] or 255, colour[2] or 255, colour[3] or 255, colour[4] or 215)
    SetTextCentre(true)
    if o.outline ~= false then SetTextOutline() end
    BeginTextCommandDisplayText('STRING')
    for i = 1, #text, 99 do
        AddTextComponentSubstringPlayerName(text:sub(i, i + 98))
    end
    SetDrawOrigin(x, y, h, 0)
    EndTextCommandDisplayText(0.0, 0.0)
    ClearDrawOrigin()
    return true
end

--- Draw a marker this frame (call it every frame): `{ coords, type? (1),
--- dir?, rotation?, size? ({ 1, 1, 1 }), colour? ({ r, g, b, a }), bob?,
--- faceCamera?, rotate?, drawOnEntities? }`.
function FSX.client.drawMarker(o)
    if type(o) ~= 'table' then return false end
    local x, y, h = xyz(o.coords)
    if not x then return false end
    local dx, dy, dz = xyz(o.dir)
    local rx, ry, rz = xyz(o.rotation)
    local sx, sy, sz = xyz(o.size)
    local c = type(o.colour) == 'table' and o.colour or { 40, 160, 255, 120 }
    DrawMarker(tointeger(o.type) or 1, x + 0.0, y + 0.0, h + 0.0, dx or 0.0, dy or 0.0, dz or 0.0, rx or 0.0, ry or 0.0, rz or 0.0,
        sx or 1.0, sy or 1.0, sz or 1.0, c[1] or 40, c[2] or 160, c[3] or 255, c[4] or 120,
        o.bob == true, o.faceCamera == true, 2, o.rotate == true, nil, nil, o.drawOnEntities == true)
    return true
end

AddEventHandler('onClientResourceStop', function(name)
    if name ~= RESOURCE then
        return
    end
    stopped = true
    for blip in pairs(blips) do
        if DoesBlipExist(blip) then RemoveBlip(blip) end
    end
    blips = {}
end)
