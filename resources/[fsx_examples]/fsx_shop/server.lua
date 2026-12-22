-- SPDX-License-Identifier: Apache-2.0
-- The purchase with a reusable reference. prepareWater, confirmWater and
-- settleWater are the three steps; the controller around them keeps at most
-- one order per character and never turns a repeated confirmation into a
-- fresh order.

local function prepareWater(actor)
    local offer, err = FSX.shop.offer(actor, 'pier.water')
    if not offer then return nil, err end
    local id, idErr = FSX.operation.new(actor)
    if not id then return nil, idErr end
    return {
        id = id,
        actor = actor,
        unitPrice = offer.unitPrice,
        currency = offer.currency,
        input = {offerId = offer.id, offerVersion = offer.version, quantity = 2}
    }
end

local function confirmWater(order)
    local receipt, err = FSX.shop.purchase(order.actor, order.input, order.id)
    if not receipt then
        if err.code == 'OUTCOME_UNKNOWN' then
            return 'pending', order.id
        end
        return 'error', err.code
    end
    if receipt.status == 'committed' then
        return 'paid', receipt.result.total
    end
    return receipt.status, receipt.reason
end

local function settleWater(actor, id, reply)
    FSX.operation.resolve(actor, id, function(receipt, err)
        if not receipt then
            return reply('Keep your reference. Support can check this order.', err.code)
        end
        if receipt.status == 'committed' then
            return reply('Paid. The items are already in your bag.', receipt.result.total)
        end
        reply('No purchase was made.', receipt.reason)
    end)
end

-- ------------------------------------------------------------ controller

-- How long an unsent order's terms stay on screen.
local LIFETIME_MS = 60000
-- Receipt reasons. settleWater's detail is a paid total, one of these for a
-- declined or cancelled receipt, or else an error code.
local REASONS = {
    SLOT_TAKEN = true, POLICY_DENIED = true, STATE_CHANGED = true, LIMIT_EXCEEDED = true,
    RECIPIENT_UNAVAILABLE = true, INSUFFICIENT_FUNDS = true, OFFER_CHANGED = true,
    OUT_OF_STOCK = true, NO_CAPACITY = true, CANCELLED = true,
}

--- Whether settleWater's detail comes from a receipt, which ends the order.
local function settled(detail)
    return REASONS[detail] == true or (type(detail) == 'string' and detail:match('^%d+$') ~= nil)
end

-- Refusals that prove an order was not executed by this attempt. Any other
-- error, including a code this resource does not know, keeps the ID.
local DEFINITE = {
    INVALID_ARGUMENT = true, NOT_YIELDABLE = true, UNSUPPORTED = true, FORBIDDEN = true,
    NOT_READY = true, STALE_SESSION = true, OVERLOADED = true, UNAVAILABLE = true,
    DEADLINE_EXCEEDED = true,
}

-- character ID -> { order = prepareWater's record, state, expires }
-- state: 'preparing' (terms being fetched), 'proposed' (never sent),
-- 'sending' (in flight), 'pending' (sent, outcome unknown) or 'settling'.
local orders = {}

local function owner(actor)
    local profile = FSX.player(actor, 'profile')
    return profile and profile.characterId
end

local function same(a, b)
    return a.sessionId == b.sessionId and a.generation == b.generation
end

local function money(minor, currency)
    return ('%s %s'):format(minor, currency)
end

FSX.command('water', function(ctx)
    local key = owner(ctx.actor)
    if not key then
        return ctx.reply('Your character is not ready.')
    end
    local entry = orders[key]
    if entry and entry.state == 'proposed' and (not same(entry.order.actor, ctx.actor) or GetGameTimer() > entry.expires) then
        orders[key], entry = nil, nil -- never sent: safe to forget
    end
    if entry then
        if entry.state == 'preparing' then
            return ctx.reply('Your order is being prepared. Please wait.')
        end
        return ctx.reply(('Order %s is open. /water_buy confirms it, /water_settle settles it.'):format(entry.order.id))
    end
    -- Hold the slot while prepareWater waits, so a second /water cannot
    -- replace an order that is being confirmed meanwhile.
    local slot = { state = 'preparing' }
    orders[key] = slot
    local ok, order, err = pcall(prepareWater, ctx.actor)
    if orders[key] ~= slot then
        return -- the slot was released meanwhile (never by an order)
    end
    if not ok or not order then
        orders[key] = nil
        return ctx.reply('The pier is not selling right now (' .. (ok and err.code or 'error') .. ').')
    end
    slot.order, slot.state, slot.expires = order, 'proposed', GetGameTimer() + LIFETIME_MS
    local quantity = order.input.quantity
    ctx.reply(('%d x water at %s each, %s in total. Reference %s. Confirm with /water_buy'):format(quantity,
        money(order.unitPrice, order.currency), money(math.tointeger(tonumber(order.unitPrice)) * quantity, order.currency), order.id))
end)

FSX.command('water_buy', function(ctx)
    local key = owner(ctx.actor)
    local entry = key and orders[key]
    if not entry then
        return ctx.reply('No open order. See the offer with /water')
    end
    if entry.state == 'preparing' then
        return ctx.reply('Your order is being prepared. Please wait.')
    end
    if entry.state == 'sending' or entry.state == 'settling' then
        return ctx.reply('Your order is being sent. Please wait.')
    end
    if entry.state == 'proposed' then
        if not same(entry.order.actor, ctx.actor) or GetGameTimer() > entry.expires then
            orders[key] = nil
            return ctx.reply('That offer expired. See it again with /water')
        end
    elseif not same(entry.order.actor, ctx.actor) then
        -- Sent under an earlier selection: settle it with this handle.
        return ctx.reply(('Order %s is pending. Settle it with /water_settle'):format(entry.order.id))
    end
    local was = entry.state
    entry.state = 'sending'
    local ok, status, detail = pcall(confirmWater, entry.order)
    if not ok then
        -- It may have been sent: keep the ID until a receipt answers it.
        entry.state = 'pending'
        print(('[fsx_shop] confirm %s failed: %s'):format(entry.order.id, tostring(status)))
        return ctx.reply(('Order %s could not be confirmed. /water_settle settles it.'):format(entry.order.id))
    end
    if status == 'pending' then
        entry.state = 'pending'
        return ctx.reply(('Order %s is pending. /water_buy sends the same order again; /water_settle settles it.'):format(detail))
    end
    if status == 'error' then
        if was == 'proposed' and DEFINITE[detail] then
            orders[key] = nil -- never executed: no attempt reached the core's executor
        else
            entry.state = 'pending' -- it may have run: only a receipt ends it
        end
        return ctx.reply('The order was not accepted (' .. tostring(detail) .. ').')
    end
    orders[key] = nil
    if status == 'paid' then
        return ctx.reply(('Paid %s. The water is in your bag.'):format(money(detail, entry.order.currency)))
    end
    ctx.reply(('No purchase was made (%s).'):format(tostring(detail)))
end)

FSX.command('water_settle', function(ctx)
    local key = owner(ctx.actor)
    local entry = key and orders[key]
    if not entry or entry.state == 'proposed' or entry.state == 'preparing' then
        return ctx.reply('No order is waiting to be settled.')
    end
    if entry.state ~= 'pending' then
        return ctx.reply('Your order is being sent. Please wait.')
    end
    entry.state = 'settling'
    settleWater(ctx.actor, entry.order.id, function(text, detail)
        local final = settled(detail)
        if orders[key] == entry then
            if final then
                orders[key] = nil -- a receipt settled it for good
            else
                entry.state = 'pending' -- no answer: keep the reference
            end
        end
        if not final then
            print(('[fsx_shop] settle %s: %s'):format(entry.order.id, tostring(detail)))
        end
        ctx.reply(text)
    end)
end)

FSX.command('water_status', function(ctx)
    local key = owner(ctx.actor)
    local entry = key and orders[key]
    if not entry then
        return ctx.reply('No open order.')
    end
    if entry.state == 'preparing' then
        return ctx.reply('Your order is being prepared. Please wait.')
    end
    if entry.state == 'proposed' then
        if GetGameTimer() > entry.expires then
            return ctx.reply(('Order %s expired before it was sent. See the offer again with /water'):format(entry.order.id))
        end
        return ctx.reply(('Order %s has not been sent.'):format(entry.order.id))
    end
    local receipt, err = FSX.operation.get(ctx.actor, entry.order.id)
    if not receipt then
        if err.code == 'NO_RECEIPT' then
            return ctx.reply(('Order %s has no answer yet. /water_settle settles it.'):format(entry.order.id))
        end
        return ctx.reply('The order cannot be checked right now (' .. err.code .. ').')
    end
    ctx.reply(('Order %s: %s.'):format(entry.order.id, receipt.status))
end)

FSX.command('water_cancel', function(ctx)
    local key = owner(ctx.actor)
    local entry = key and orders[key]
    if not entry then
        return ctx.reply('No open order.')
    end
    if entry.state == 'preparing' then
        return ctx.reply('Your order is being prepared. Please wait.')
    end
    if entry.state ~= 'proposed' then
        return ctx.reply('That order was sent. Settle it with /water_settle')
    end
    orders[key] = nil
    ctx.reply('Order dropped. Nothing was sent.')
end)

FSX.command('water_recent', function(ctx)
    local page, err = FSX.operation.recent(ctx.actor)
    if not page then
        return ctx.reply('Receipts are not available right now (' .. err.code .. ').')
    end
    if #page.items == 0 then
        return ctx.reply('No receipts from this shop.')
    end
    for i = 1, math.min(#page.items, 5) do
        local r = page.items[i]
        ctx.reply(('#%s %s %s'):format(r.sequence, r.status, r.reason or (r.result and r.result.total) or ''))
    end
end)
