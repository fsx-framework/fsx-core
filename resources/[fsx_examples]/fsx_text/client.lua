-- SPDX-License-Identifier: Apache-2.0
-- Shows FSX text as a feed notification and in the F8 console. The text is
-- already plain (no control characters, at most 240 bytes); `~` starts a
-- GTA text format code, so it is removed rather than interpreted.
RegisterNetEvent(GetCurrentResourceName() .. ':text', function(text)
    if type(text) ~= 'string' then
        return
    end
    text = text:gsub('~', '')
    print('[fsx] ' .. text)
    BeginTextCommandThefeedPost('STRING')
    AddTextComponentSubstringPlayerName(text)
    EndTextCommandThefeedPostTicker(false, true)
end)
