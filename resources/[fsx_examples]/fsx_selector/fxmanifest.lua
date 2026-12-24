-- SPDX-License-Identifier: Apache-2.0
-- Example character selector, using only the public SDK. Players type in the game chat or F8:
--   /chars                    list your characters
--   /char_new <slot> <name>   create a character in a slot, from 1
--   /char_play <slot>         play the character in that slot
--   /char_logout              back to character selection
-- Replies go through the presentation resource (`fsx_text` by default).
--
-- Required grants in the core config (fsx.toml):
--   [resources.fsx_selector]
--   requires = ["identity"]
--   grants = ["character.select", "character.create",
--             "operation.read", "operation.resolve"]
fx_version 'cerulean'
game 'gta5'
server_only 'yes'
dependency 'fsx_core'
server_script '@fsx_core/server/sdk.lua'
server_script 'server.lua'
