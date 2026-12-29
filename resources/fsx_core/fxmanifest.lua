-- SPDX-License-Identifier: GPL-3.0-only
-- The FSX core adapter resource. The Lua SDK in server/sdk.lua and
-- client/sdk.lua is Apache-2.0 and is loaded by consumer resources, not by
-- this manifest. client/sdk.lua, client/lib.lua and shared/lib.lua are listed
-- in `files` so a consumer's client can load them; no fsx_core code runs on
-- the client.
fx_version 'cerulean'
game 'gta5'
name 'fsx_core'
author 'FSX Framework contributors'
description 'FSX Core adapter and Lua SDK'
version '1.2.0'
node_version '22'
dependency '/onesync'
files {
    'client/sdk.lua',
    'client/lib.lua',
    -- FSX.lib: pure-Lua utilities for server and client.
    'shared/lib.lua',
}
server_scripts {
    'server/turns.js',
    'server/wire.js',
    'server/link.js',
    'server/events.js',
    'server/consumers.js',
    'server/catalog.js',
    'server/roster.js',
    'server/ids.js',
    'server/entities.js',
    'server/view.js',
    'server/fresh.js',
    'server/expiry.js',
    'server/adapter.js',
    'server/gameplay.js',
    'server/resource_calls.js',
    'server/players.js',
    'server/vehicles.js',
    'server/clientsync.js',
    'server/rpc.js',
    'server/uses.js',
    'server/bags.js',
    'server/items.js',
    'server/quick_rules.js',
    'server/quick.js',
    'server/suggest.js',
    'server/principals.js',
    'server/logs.js',
    'server/gate.js',
    'server/queue.js',
    'server/txadmin.js',
    'server/extensions.js',
    'server/buckets.js',
    'server/cron.js',
    'server/fanout.js',
    'server/platform.js',
}
