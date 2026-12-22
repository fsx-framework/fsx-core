-- SPDX-License-Identifier: Apache-2.0
-- The default FSX presentation resource: shows the plain text that server
-- resources send with FSX.notify or a command's ctx.reply to the one player
-- it is meant for. It needs no grant and no dependency on fsx_core.
--
-- The SDK sends the client event `<resource>:text` of the resource named by
-- the server ConVar `fsx_presentation` (default `fsx_text`), with one plain
-- string. To use your own UI instead, handle that event there and set
--   set fsx_presentation my_ui
-- in the server config. Render the text as plain text, never as markup.
fx_version 'cerulean'
game 'gta5'
client_script 'client.lua'
