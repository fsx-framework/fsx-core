-- SPDX-License-Identifier: Apache-2.0
-- Example order resource for the offer (two bottles of water at the
-- pier), using only the public SDK and the purchase functions.
--   /water          see the offer and get an order reference
--   /water_buy      confirm it (repeating sends the same order, never a new one)
--   /water_settle   settle an order whose outcome is unknown
--   /water_status   look at the order without changing it
--   /water_cancel   drop an order that was never sent
--   /water_recent   your recent receipts from this shop
--
-- Core config (fsx.toml), with the catalog fragment:
--   [resources.fsx_shop]
--   requires = ["shop"]
--   grants = ["profile.read", "shop.read", "shop.buy",
--             "operation.read", "operation.resolve"]
--   offers = ["pier.water"]
-- profile.read keys each order by character, so only the same character
-- can confirm or settle it, also after choosing it again.
fx_version 'cerulean'
game 'gta5'
server_only 'yes'
dependency 'fsx_core'
server_script '@fsx_core/server/sdk.lua'
server_script 'server.lua'
