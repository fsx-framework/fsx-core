-- SPDX-License-Identifier: Apache-2.0
-- FSX.lib: small pure-Lua utilities for any FSX resource,
-- server or client. Load it like the SDK:
--   shared_script '@fsx_core/shared/lib.lua'
-- It defines FSX.lib and nothing else: table, string and math helpers,
-- timers, waitFor, a UUID and an LRU cache. No natives except the
-- scheduler's (SetTimeout, Wait, GetGameTimer) in `timer` and `waitFor`.

FSX = FSX or {}
local L = {}
FSX.lib = L

-- ------------------------------------------------------------ table

L.table = {}

--- A deep copy of `t` (tables copied, cycles kept, metatables left out).
function L.table.copy(t, seen)
    if type(t) ~= 'table' then
        return t
    end
    seen = seen or {}
    if seen[t] then
        return seen[t]
    end
    local out = {}
    seen[t] = out
    for k, v in pairs(t) do
        out[L.table.copy(k, seen)] = L.table.copy(v, seen)
    end
    return out
end

--- `into` with every key of `from` set, tables merged deeply. Returns `into`.
function L.table.merge(into, from)
    for k, v in pairs(from or {}) do
        if type(v) == 'table' and type(into[k]) == 'table' then
            L.table.merge(into[k], v)
        else
            into[k] = v
        end
    end
    return into
end

--- The keys of `t`, sorted when they are all strings or all numbers.
function L.table.keys(t)
    local out = {}
    for k in pairs(t) do
        out[#out + 1] = k
    end
    pcall(table.sort, out)
    return out
end

--- Whether the list `t` holds `value`.
function L.table.contains(t, value)
    for _, v in ipairs(t) do
        if v == value then
            return true
        end
    end
    return false
end

--- A new list of `fn(v, i)` for each element.
function L.table.map(t, fn)
    local out = {}
    for i, v in ipairs(t) do
        out[i] = fn(v, i)
    end
    return out
end

--- A new list of the elements for which `fn(v, i)` is true.
function L.table.filter(t, fn)
    local out = {}
    for i, v in ipairs(t) do
        if fn(v, i) then
            out[#out + 1] = v
        end
    end
    return out
end

--- The number of keys of any table.
function L.table.count(t)
    local n = 0
    for _ in pairs(t) do
        n = n + 1
    end
    return n
end

-- ------------------------------------------------------------ string

L.string = {}

--- `s` split on the plain separator `sep` (default ','), empty parts kept.
function L.string.split(s, sep)
    sep = sep or ','
    local out, from = {}, 1
    while true do
        local at = s:find(sep, from, true)
        if not at then
            out[#out + 1] = s:sub(from)
            return out
        end
        out[#out + 1] = s:sub(from, at - 1)
        from = at + #sep
    end
end

function L.string.trim(s)
    return (s:gsub('^%s+', ''):gsub('%s+$', ''))
end

function L.string.startsWith(s, prefix)
    return s:sub(1, #prefix) == prefix
end

function L.string.endsWith(s, suffix)
    return suffix == '' or s:sub(-#suffix) == suffix
end

local ALPHANUMERIC = 'ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789'

--- `n` random characters from `alphabet` (default A-Z 0-9). Not for secrets.
function L.string.random(n, alphabet)
    alphabet = alphabet or ALPHANUMERIC
    local out = {}
    for i = 1, n do
        local at = math.random(#alphabet)
        out[i] = alphabet:sub(at, at)
    end
    return table.concat(out)
end

-- ------------------------------------------------------------ math

L.math = {}

--- `n` rounded half away from zero to `decimals` places (default 0).
function L.math.round(n, decimals)
    local m = 10 ^ (decimals or 0)
    local r = n >= 0 and math.floor(n * m + 0.5) / m or math.ceil(n * m - 0.5) / m
    return decimals and decimals > 0 and r or math.tointeger(r) or r
end

function L.math.clamp(n, lo, hi)
    return math.max(lo, math.min(hi, n))
end

--- Linear interpolation from `a` to `b` at `t` (0-1).
function L.math.lerp(a, b, t)
    return a + (b - a) * t
end

-- ------------------------------------------------------------ timers

--- Run `fn` after `ms`; returns a cancel function. With `repeat_`, again
--- every `ms` until cancelled or `fn` returns false.
function L.timer(ms, fn, repeat_)
    local cancelled = false
    local function tick()
        if cancelled then
            return
        end
        if fn() == false or not repeat_ then
            cancelled = true
            return
        end
        SetTimeout(ms, tick)
    end
    SetTimeout(ms, tick)
    return function()
        cancelled = true
    end
end

--- In a coroutine: wait until `fn()` returns a value other than nil or
--- false, checking every `intervalMs` (default 100) for at most
--- `timeoutMs` (default 5000). Returns the value, or nil and 'timeout'.
function L.waitFor(fn, timeoutMs, intervalMs)
    local deadline = GetGameTimer() + (timeoutMs or 5000)
    while true do
        local v = fn()
        if v ~= nil and v ~= false then
            return v
        end
        if GetGameTimer() >= deadline then
            return nil, 'timeout'
        end
        Wait(intervalMs or 100)
    end
end

-- ------------------------------------------------------------ uuid

--- A random version 4 UUID (math.random: unique enough for keys, not a secret).
function L.uuid()
    return (('xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx'):gsub('[xy]', function(c)
        local v = c == 'x' and math.random(0, 15) or math.random(8, 11)
        return ('%x'):format(v)
    end))
end

-- ------------------------------------------------------------ LRU

--- A least-recently-used cache of at most `capacity` entries: `get(k)`,
--- `set(k, v)` (nil deletes), `delete(k)`, `size()`.
function L.lru(capacity)
    assert(math.type(capacity) == 'integer' and capacity > 0, 'capacity must be a positive integer')
    -- A doubly linked list from newest to oldest, and key -> node.
    local nodes, head, tail, size = {}, nil, nil, 0
    local function unlink(n)
        if n.prev then n.prev.next = n.next else head = n.next end
        if n.next then n.next.prev = n.prev else tail = n.prev end
        n.prev, n.next = nil, nil
    end
    local function front(n)
        n.next = head
        if head then head.prev = n end
        head = n
        tail = tail or n
    end
    local cache = {}
    function cache.get(k)
        local n = nodes[k]
        if not n then
            return nil
        end
        unlink(n)
        front(n)
        return n.value
    end
    function cache.delete(k)
        local n = nodes[k]
        if n then
            unlink(n)
            nodes[k] = nil
            size = size - 1
        end
    end
    function cache.set(k, v)
        if v == nil then
            return cache.delete(k)
        end
        local n = nodes[k]
        if n then
            n.value = v
            unlink(n)
            front(n)
            return
        end
        n = { key = k, value = v }
        nodes[k] = n
        front(n)
        size = size + 1
        if size > capacity then
            cache.delete(tail.key)
        end
    end
    function cache.size()
        return size
    end
    return cache
end

return L
