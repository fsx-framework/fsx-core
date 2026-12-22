-- SPDX-License-Identifier: Apache-2.0
-- A job resource driven by config.lua. Membership and counts are local
-- and advisory (FSX.groups.has, FSX.groups.count); the duty change itself
-- is checked by the core against the current view revision, and the
-- primary-job change is a durable operation with its own ID.

local group, title = Config.group, Config.title
local commands = Config.commands

local function onOff(duty)
    return duty and 'on' or 'off'
end

--- How a member makes this job primary, or nothing without the command.
local function primaryHint()
    if not commands.primary then
        return ''
    end
    return (' /%s makes it your primary job.'):format(commands.primary)
end

FSX.command(commands.status, function(ctx)
    local held, err = FSX.groups.has(ctx.actor, group, 0)
    if err then
        return ctx.reply('Your character is not ready.')
    end
    if not held then
        return ctx.reply(('You are not a %s.'):format(title))
    end
    local job, jerr = FSX.player(ctx.actor, 'job')
    if not job then
        if jerr.code == 'NO_JOB' then
            return ctx.reply(('You are a %s, but it is not your primary job.%s'):format(title, primaryHint()))
        end
        return ctx.reply('Your character is not ready.')
    end
    if job.groupId ~= group then
        return ctx.reply(('You are a %s, but your primary job is %s.%s'):format(title, job.label, primaryHint()))
    end
    ctx.reply(('%s, %s. You are %s duty.'):format(job.label, job.gradeLabel, onOff(job.duty)))
end)

--- Set duty against the revision just read. A stale revision means the
--- view moved meanwhile: read again and retry once. On an uncertain
--- answer, read the current duty before changing it again.
local function setDuty(ctx, enabled)
    for _ = 1, 2 do
        local fresh, err = FSX.readFresh(ctx.actor, 'job')
        if not fresh then
            if err.code == 'NO_JOB' then
                return ctx.reply(('Make %s your primary job first.%s'):format(title, primaryHint()))
            end
            return ctx.reply('Your character is not ready.')
        end
        local job = fresh.value
        if job.groupId ~= group then
            return ctx.reply(('Your primary job is %s, not %s.%s'):format(job.label, title, primaryHint()))
        end
        if job.grade < Config.minGrade then
            return ctx.reply(('Your grade may not go on duty as a %s.'):format(title))
        end
        if job.duty == enabled then
            return ctx.reply(('You are already %s duty.'):format(onOff(enabled)))
        end
        local duty, derr = FSX.groups.setDuty(ctx.actor, enabled, fresh.rev)
        if duty then
            return ctx.reply(('You are now %s duty.'):format(onOff(duty.duty)))
        end
        if derr.code ~= 'STALE_VIEW' then
            local now = FSX.readFresh(ctx.actor, 'job')
            if now and now.value then
                return ctx.reply(('Duty could not be confirmed; you are %s duty.'):format(onOff(now.value.duty)))
            end
            return ctx.reply('Duty could not be confirmed. Check it with /' .. commands.status)
        end
    end
    ctx.reply('Your job changed meanwhile. Check it and try again.')
end

FSX.command(commands.duty, function(ctx)
    local held, err = FSX.groups.has(ctx.actor, group, Config.minGrade)
    if err then
        return ctx.reply('Your character is not ready.')
    end
    if not held then
        return ctx.reply(('You are not a %s.'):format(title))
    end
    setDuty(ctx, ctx.args.state == 'on')
end, { args = { { name = 'state', type = 'choice', values = { 'on', 'off' } } } })

FSX.command(commands.count, function(ctx)
    local onDuty, err = FSX.groups.count(group, true)
    if not onDuty then
        return ctx.reply('Counts are not available (' .. err.code .. ').')
    end
    local online = FSX.groups.count(group, false)
    ctx.reply(('%d %s(s) on duty, %d online.'):format(onDuty, title, online))
end)

-- The player's choice of primary job. An operator grants membership; only the
-- player makes a job primary.
if commands.primary then
    -- character ID -> the operation ID of a change awaiting a terminal
    -- answer, so repeating the command after an unknown outcome sends the
    -- same change again, never a second one.
    local pending = {}

    FSX.command(commands.primary, function(ctx)
        local held, err = FSX.groups.has(ctx.actor, group, 0)
        if err then
            return ctx.reply('Your character is not ready.')
        end
        if not held then
            return ctx.reply(('You are not a %s.'):format(title))
        end
        local profile = FSX.player(ctx.actor, 'profile')
        if not profile then
            return ctx.reply('Your character is not ready.')
        end
        local key = profile.characterId
        if not pending[key] then
            local job = FSX.player(ctx.actor, 'job')
            if job and job.groupId == group then
                return ctx.reply(('%s is already your primary job.'):format(job.label))
            end
            local id, idErr = FSX.operation.new(ctx.actor)
            if not id then
                return ctx.reply('Your job cannot be changed right now (' .. idErr.code .. ').')
            end
            pending[key] = id
        end
        local receipt, perr = FSX.groups.setPrimary(ctx.actor, { groupId = group }, pending[key])
        if not receipt then
            if perr.code == 'OUTCOME_UNKNOWN' then
                return ctx.reply(('Your job change was not confirmed. Repeat /%s to settle it.'):format(commands.primary))
            end
            pending[key] = nil
            return ctx.reply('Your job was not changed (' .. perr.code .. ').')
        end
        pending[key] = nil
        if receipt.status ~= 'committed' then
            return ctx.reply('Your job was not changed (' .. tostring(receipt.reason) .. ').')
        end
        local job = FSX.player(ctx.actor, 'job')
        ctx.reply(('%s is now your primary job. You are off duty.'):format(job and job.label or title))
    end)
end
