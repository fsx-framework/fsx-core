-- SPDX-License-Identifier: Apache-2.0
-- A character selector on FSX.command with `selecting = true`: each command
-- runs only for a player who is choosing a character, and its reply checks
-- that account handle. After a selection the account handle is stale, so
-- the confirmation goes to the new actor with FSX.notify.

-- source -> { sessionId, key, id }: one retained operation ID per create,
-- so repeating the command after an unknown outcome never creates twice.
local creating = {}

AddEventHandler('playerDropped', function()
    creating[source] = nil
end)

local function slotOf(list, slot)
    for _, c in ipairs(list) do
        if c.slot == slot then
            return c
        end
    end
    return nil
end

FSX.command('chars', function(ctx)
    local list, err = FSX.character.list(ctx.account)
    if not list then
        return ctx.reply('Your characters are not available right now (' .. err.code .. ').')
    end
    if #list == 0 then
        return ctx.reply('No characters yet. Create one: /char_new 1 Ada Lovelace')
    end
    for _, c in ipairs(list) do
        ctx.reply(('Slot %d: %s'):format(c.slot, c.displayName))
    end
end, { selecting = true })

FSX.command('char_new', function(ctx)
    local slot, name = ctx.args.slot, ctx.args.name
    local key = ('%d:%s'):format(slot, name)
    local pending = creating[ctx.source]
    if not pending or pending.sessionId ~= ctx.account.sessionId or pending.key ~= key then
        local id, idErr = FSX.operation.new(ctx.account)
        if not id then
            if idErr.code == 'STALE_SESSION' then
                return ctx.reply('You are no longer choosing a character.')
            end
            return ctx.reply('Characters cannot be created right now (' .. idErr.code .. ').')
        end
        pending = { sessionId = ctx.account.sessionId, key = key, id = id }
        creating[ctx.source] = pending
    end
    local receipt, err = FSX.character.create(ctx.account, { slot = slot, displayName = name }, pending.id)
    if not receipt then
        if err.code == 'OUTCOME_UNKNOWN' then
            return ctx.reply('The server did not confirm in time. Repeat the same command to settle it.')
        end
        creating[ctx.source] = nil
        return ctx.reply('Could not create the character (' .. err.code .. ').')
    end
    creating[ctx.source] = nil
    if receipt.status == 'committed' then
        return ctx.reply(('Created %s in slot %d. Play: /char_play %d'):format(name, slot, slot))
    end
    if receipt.reason == 'SLOT_TAKEN' then
        return ctx.reply(('Slot %d is taken.'):format(slot))
    end
    ctx.reply('Not created (' .. tostring(receipt.reason) .. ').')
end, {
    selecting = true,
    args = {
        { name = 'slot', type = 'integer', min = 1, max = 16 },
        { name = 'name', type = 'text', maxLength = 48 },
    },
})

FSX.command('char_play', function(ctx)
    local list, err = FSX.character.list(ctx.account)
    if not list then
        return ctx.reply('Your characters are not available right now (' .. err.code .. ').')
    end
    local c = slotOf(list, ctx.args.slot)
    if not c then
        return ctx.reply('No character in that slot. See /chars')
    end
    local actor, serr = FSX.character.select(ctx.account, c.characterId)
    if not actor then
        return ctx.reply('Could not select that character (' .. serr.code .. ').')
    end
    -- ctx.account is stale now: speak to the new actor.
    FSX.notify(actor, ('Playing as %s.'):format(c.displayName))
end, { selecting = true, args = { { name = 'slot', type = 'integer', min = 1, max = 16 } } })

FSX.command('char_logout', function(ctx)
    local account, err = FSX.character.logout(ctx.actor)
    if not account then
        return ctx.reply('Could not log out (' .. err.code .. ').')
    end
    FSX.notify(account, 'Back to character selection. See /chars')
end)
