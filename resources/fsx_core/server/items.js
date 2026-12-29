// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * Item use dispatch and the item read helpers and bag tracking of the
 * fsx_core adapter. Loads after server/adapter.js, server/gameplay.js and the
 * pure modules server/uses.js and server/bags.js, and before
 * server/extensions.js, which uses `FSXItems` for the client `inventory`
 * field.
 *
 * - Use: the catalog's `[items.<id>.use] handler` names a resource. That
 *   resource registers a function per item (`fsxInventoryOnUse`), refused
 *   when the known catalog names another handler. The inventory screen
 *   asks for a use (`fsxInventoryRequestUse`, needs inventory.use and
 *   inventory.read): the adapter lists the actor's bag as the screen,
 *   checks that the slot still holds the item, and runs the handler with
 *   `{ source, actor, slot, itemId, instanceId?, metadata?, quantity,
 *   label, expectedVersion, requestedBy }`. The handler then calls
 *   `inventory.use` itself. An item without a handler answers
 *   `{ dispatched = false }`: the screen calls `inventory.use` as before.
 * - Helpers: count, has and canCarry read the actor's bag as the calling
 *   resource (inventory.read), or the tracked bag when it is current, and
 *   the catalog the adapter keeps per link.
 * - Tracking: with `inventory` in `[adapter] client_fields`, the adapter
 *   lists each ready player's bag as fsx_core itself, which needs
 *   `[resources.fsx_core] grants = ["inventory.read"]`, after load and
 *   after each change, and pushes it to that player's client.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope (left unindented).
 */
(() => {
const A = globalThis.FSXAdapter;
const MAX_PAGES = 64;
const MAX_SLOT = 100000;
/** Calls that change bags: their committed receipts outdate a tracked bag. */
const BAG_METHODS = new Set([
  'inventory.move', 'inventory.transfer', 'inventory.drop', 'inventory.give', 'inventory.use',
  'inventory.grant', 'inventory.take', 'inventory.setMetadata', 'shop.purchase',
]);

const invalid = (text) => A.err('INVALID_ARGUMENT', text, 'fix');
const QUANTITY = 'quantity must be 1 to 1000000';

// ------------------------------------------------------------- catalog

/** `{ digest, items: Map(id -> definition) }` of the current link, or null. */
let catalog = null;
/** A read for checking registrations is under way. */
let checking = false;
/** Bumped by each link: a catalog read of an older link is not kept. */
let era = 0;

const NOT_NAMED = Object.freeze(A.err('FORBIDDEN', 'the catalog does not name this resource as the use handler of that item', 'never'));

function keepCatalog(merged) {
  const items = new Map();
  for (const def of merged.items) items.set(def.id, Object.freeze(def));
  catalog = Object.freeze({ digest: merged.configDigest, items });
  const gone = uses.verify((itemId, owner) => handlerOf(itemId) === owner, NOT_NAMED);
  for (const [itemId, owner] of gone) A.mark('uses.handler_refused', { itemId, resource: owner });
  return catalog;
}

/** The catalog: within the call when this link has it, else read as `who`. */
function catalogFor(who, cb) {
  if (catalog) {
    cb(catalog, null);
    return null;
  }
  const at = era;
  return FSXGameplay.readCatalog(who, (merged, error) => {
    if (error) return cb(null, error);
    if (at !== era) return cb(null, A.err('UNAVAILABLE', 'the core link changed while the catalog was read', 'backoff'));
    return cb(catalog || keepCatalog(merged), null);
  });
}

/**
 * Read the catalog to check registrations: as `who`, or as fsx_core when
 * `who` may not read it. Once at a time.
 */
function checkRegistrations(who) {
  if (catalog || checking) return;
  checking = true;
  const done = (fallback) => (cat, error) => {
    if (!error) {
      checking = false;
      return;
    }
    if (fallback && error.code === 'FORBIDDEN') {
      const refused = catalogFor(A.self(), done(false));
      if (!refused) return;
    }
    checking = false;
    A.mark('uses.catalog_unread', { code: error.code });
  };
  const refused = catalogFor(who, done(true));
  if (refused) done(true)(null, refused);
}

/** The resource the catalog names for using `itemId`, or null. */
function handlerOf(itemId) {
  const def = catalog && catalog.items.get(itemId);
  return def && def.use && typeof def.use.handler === 'string' ? def.use.handler : null;
}

// ------------------------------------------------------------- bags

/** Every page of the actor's bag as `who`: `{ version, slotLimit, massLimitG, items }`. */
function listBag(who, handle, cb, before) {
  const bag = { version: null, slotLimit: 0, massLimitG: 0, items: [] };
  let pages = 0;
  const read = (cursor) => A.callAs(who, 'inventory.list', handle, cursor ? { cursor } : {}, null, (page, error) => {
    if (error) return cb(null, error);
    pages++;
    if (bag.version !== null && page.version !== bag.version) {
      return cb(null, A.err('STALE_CURSOR', 'the bag changed while it was read; read it again', 'refresh'));
    }
    bag.version = page.version;
    bag.slotLimit = page.slotLimit;
    bag.massLimitG = page.massLimitG;
    bag.items.push(...page.items);
    if (typeof page.nextCursor !== 'string') return cb(bag, null);
    if (pages >= MAX_PAGES || page.nextCursor === cursor) {
      return cb(null, A.err('INCOMPATIBLE', 'the core sent a bag this adapter cannot read', 'operator'));
    }
    const refused = read(page.nextCursor);
    if (refused) cb(null, refused);
    return undefined;
  }, null, before ? { before } : {});
  return read(null);
}

let tracking = false;
let trackRefused = false;
const refreshedHooks = [];

const bags = FSXBags.createCache({
  timers: { setTimeout, clearTimeout },
  read: (record, cb) => {
    const refused = listBag(A.self(), A.handleOf(record), cb);
    if (refused) setImmediate(() => cb(null, refused));
  },
  schedule: FSXTurns.soon,
  refreshed: (record, bag, error) => {
    if (error && error.code === 'FORBIDDEN' && !trackRefused) {
      trackRefused = true;
      A.mark('items.track_refused', { reason: 'the client inventory field needs [resources.fsx_core] grants = ["inventory.read"]' });
    }
    const src = A.sourceOf(record.sessionId);
    if (src === null || A.player(src) !== record) return;
    for (const fn of refreshedHooks) fn(src, record);
  },
});

/** Read the bag again: nobody may go on with what was read before. */
function touch(record) {
  bags.touch(record);
  A.outdated(record);
}

/** The bag a caller may read from the cache: tracked, current and the caller holds inventory.read. */
function cachedBag(who, at) {
  if (!tracking || !at || at.record.state !== 'ready' || at.record.repair) return null;
  if (!who.entry.registered || who.entry.denied || !who.entry.grants.includes('inventory.read')) return null;
  return bags.get(at.record);
}

const uses = FSXUses.create({
  timers: { setTimeout, clearTimeout },
  mark: A.mark,
  clean: FSXRpc.cleanError,
  size: FSXRpc.size,
});

A.observe({
  linked() {
    // A new link may come with a new configuration.
    catalog = null;
    checking = false;
    era++;
    bags.clear();
  },
  loaded(src, record) { if (tracking) touch(record); },
  resynced(src, record) { if (tracking) touch(record); },
  changed(src, record, rev, fields, bagKnown) { if (tracking && !bagKnown && fields.includes('inventory')) touch(record); },
  closed(src, record) {
    bags.forget(record);
    uses.dropPlayer(src);
  },
  answered(method, src, record, input, value) {
    if (!tracking || !BAG_METHODS.has(method) || !value || value.status !== 'committed') return;
    touch(record);
    for (const id of [input && input.toCharacterId, input && input.characterId]) {
      const other = typeof id === 'string' ? A.ids.character(id) : null;
      if (other && other !== record) touch(other);
    }
  },
});

on('onResourceStop', (name) => {
  if (name !== GetCurrentResourceName()) uses.dropResource(name);
});

// ------------------------------------------------------------- exports

/** A positive integer quantity, `fallback` when absent, or null. */
function quantityOf(v, fallback) {
  if (v === undefined || v === null) return fallback;
  return Number.isInteger(v) && v >= 1 && v <= FSXBags.MAX_QUANTITY ? v : null;
}

/**
 * The caller's bag and catalog for a helper: `work(bag, catalog, at)`
 * returns `{ value }` or `{ error }`. Answers within the call when both are
 * in memory; the SDK still runs a script's callback on a later turn.
 */
function withBag(handle, itemId, cb, work, problem = null) {
  if (typeof cb !== 'function') return invalid('a callback is required');
  const who = A.consumer();
  if (who.error) return who.error;
  if (typeof itemId !== 'string' || !FSXUses.ITEM.test(itemId)) return invalid('itemId must be an item ID');
  if (problem) return invalid(problem);
  const finish = (bag) => {
    const refused = catalogFor(who, (cat, error) => {
      if (error) return cb(null, error);
      const out = work(bag, cat, A.current(handle));
      return cb(out.error ? null : out.value, out.error || null);
    });
    if (refused) cb(null, refused);
  };
  const cached = cachedBag(who, A.current(handle));
  if (cached) {
    finish(cached);
    return null;
  }
  return listBag(who, handle, (bag, error) => (error ? cb(null, error) : finish(bag)));
}

const api = {
  /**
   * Register the calling resource's use handler for `itemId`:
   * `handler(ctx, respond)`. Refused when the known catalog names another
   * resource; when the catalog arrives later and does not name it, it is
   * dropped and `refused(err)` runs. Returns null or an error.
   */
  fsxInventoryOnUse(itemId, handler, refused) {
    const who = A.consumer();
    if (who.error) return who.error;
    if (catalog) {
      if (!catalog.items.has(itemId)) return invalid('unknown item');
      if (handlerOf(itemId) !== who.name) return NOT_NAMED;
    }
    const problem = uses.register(who.name, itemId, handler, refused);
    if (!problem) checkRegistrations(who);
    return problem;
  },
  /** Withdraw the calling resource's use handler. Idempotent. */
  fsxInventoryOffUse(itemId) {
    const who = A.consumer();
    return who.error ? false : uses.unregister(who.name, itemId);
  },
  /**
   * The inventory screen asks to use the item in `slot`: `{ slot, itemId,
   * instanceId? }`. Answers `{ dispatched = true, result }` with the
   * handler's reply, `{ dispatched = false }` for an item without a
   * handler, or an error.
   */
  fsxInventoryRequestUse(handle, input, cb) {
    if (typeof cb !== 'function') return invalid('a callback is required');
    const who = A.consumer();
    if (who.error) return who.error;
    const slot = input && input.slot;
    const itemId = input && input.itemId;
    const instanceId = input && input.instanceId !== null ? input.instanceId : undefined;
    if (!Number.isInteger(slot) || slot < 1 || slot > MAX_SLOT) return invalid('slot must be a slot number');
    if (typeof itemId !== 'string' || !FSXUses.ITEM.test(itemId)) return invalid('itemId must be an item ID');
    if (instanceId !== undefined && typeof instanceId !== 'string') return invalid('instanceId must be a string');
    const forbidden = () => (who.entry.grants.includes('inventory.use')
      ? null
      : A.err('FORBIDDEN', 'this resource may not use items', 'never'));
    if (who.entry.registered && forbidden()) return forbidden();
    return listBag(who, handle, (bag, error) => {
      if (error) return cb(null, error);
      const stack = bag.items.find((s) => s.slot === slot);
      if (!stack || stack.itemId !== itemId || (instanceId !== undefined && stack.instanceId !== instanceId)) {
        return cb(null, A.err('INVALID_ARGUMENT', 'that slot does not hold this item; list the bag again', 'refresh'));
      }
      const refused = catalogFor(who, (cat, cerr) => {
        if (cerr) return cb(null, cerr);
        const def = cat.items.get(itemId);
        if (!def || !def.use) return cb(null, A.err('INVALID_ARGUMENT', 'that item is not usable', 'never'));
        const handler = handlerOf(itemId);
        if (!handler) return cb({ dispatched: false }, null);
        const at = A.current(handle);
        if (!at) return cb(null, A.err('STALE_SESSION', 'the handle is no longer current', 'refresh'));
        const ctx = {
          source: at.src,
          actor: A.handleOf(at.record),
          slot,
          itemId,
          quantity: stack.quantity,
          label: stack.label,
          expectedVersion: bag.version,
          requestedBy: who.name,
        };
        if (typeof stack.instanceId === 'string') {
          ctx.instanceId = stack.instanceId;
          ctx.metadata = stack.metadata;
        }
        const busy = uses.dispatch(at.src, handler, itemId, ctx, (value, herr) => (herr
          ? cb(null, herr)
          : cb({ dispatched: true, result: value }, null)));
        if (busy) cb(null, busy);
        return undefined;
      });
      if (refused) cb(null, refused);
      return undefined;
    }, forbidden);
  },
  /** Units of `itemId` in the actor's bag, across slots. */
  fsxInventoryCount(handle, itemId, cb) {
    return withBag(handle, itemId, cb, (bag) => ({ value: FSXBags.count(bag, itemId) }));
  },
  /** Whether the actor's bag holds at least `quantity` (default 1) of `itemId`. */
  fsxInventoryHas(handle, itemId, quantity, cb) {
    const q = quantityOf(quantity, 1);
    return withBag(handle, itemId, cb, (bag) => ({ value: FSXBags.count(bag, itemId) >= q }), q === null ? QUANTITY : null);
  },
  /** Whether `quantity` (default 1) of `itemId` fits in the actor's bag now. */
  fsxInventoryCanCarry(handle, itemId, quantity, cb) {
    const q = quantityOf(quantity, 1);
    return withBag(handle, itemId, cb, (bag, cat, at) => {
      const def = cat.items.get(itemId);
      if (!def) return { error: invalid('unknown item') };
      // Mass and stacks from the same bag; the view's summary only when an
      // item is unknown.
      const summary = at && at.record.view && at.record.view.inventory;
      let mass = FSXBags.massOf(bag, cat.items);
      if (mass === null && summary && Number.isFinite(summary.mass)) mass = summary.mass;
      if (mass === null) return { error: A.err('INCOMPATIBLE', 'the bag holds an item the catalog does not define', 'operator') };
      return { value: FSXBags.canCarry(bag, def, q, mass) };
    }, q === null ? QUANTITY : null);
  },
};

/**
 * `count`, `has` or `canCarry` answered inside the call, or null when the
 * bag or the catalog has to be read first or the question is refused. `bag`
 * is every item's count as `[source, json]`, which the SDK keeps until
 * fsx_view_<source % 256> changes.
 */
exports('fsxInventoryNow', (handle, question, itemId, quantity) => {
  const who = A.consumer();
  if (who.error || !A.active() || !catalog || typeof itemId !== 'string') return null;
  const at = A.current(handle);
  const bag = cachedBag(who, at);
  if (question === 'bag') {
    if (!bag) return null;
    A.reading(at.src, at.record);
    return [Number(at.src), JSON.stringify(FSXBags.counts(bag))];
  }
  const q = quantityOf(quantity, 1);
  if (!bag || q === null || !FSXUses.ITEM.test(itemId)) return null;
  if (question === 'count') return FSXBags.count(bag, itemId);
  if (question === 'has') return FSXBags.count(bag, itemId) >= q;
  const def = question === 'canCarry' ? catalog.items.get(itemId) : null;
  const mass = def ? FSXBags.massOf(bag, catalog.items) : null;
  return mass === null ? null : FSXBags.canCarry(bag, def, q, mass);
});

for (const [name, fn] of Object.entries(api)) exports(name, fn);

globalThis.FSXItems = Object.freeze({
  /** Track bags for the client `inventory` field, or stop. */
  track(on) {
    if (on === tracking) return;
    tracking = on;
    bags.clear();
  },
  tracking: () => tracking,
  /** The client `inventory` value of a ready record: the summary with the bag's version and items. */
  clientValue(record) {
    const summary = record.view && record.view.inventory;
    if (!summary) return null;
    const bag = bags.last(record);
    return bag ? { ...summary, version: bag.version, items: bag.items } : { ...summary };
  },
  /** The tracked bag of a ready record when it is current, else null. */
  bag: (record) => (tracking && record.state === 'ready' && !record.repair ? bags.get(record) : null),
  /** Replace the current bag after a change the adapter decided. */
  put(record, bag) {
    bags.put(record, bag);
    A.outdated(record);
  },
  touch: (record) => { if (tracking) touch(record); },
  /** The bag's mass in grams, or null when it holds an unknown item. */
  massOf: (bag) => (catalog ? FSXBags.massOf(bag, catalog.items) : null),
  /** The definition of an item; null while the catalog is not read yet. */
  definition(itemId) {
    if (catalog) return catalog.items.get(itemId) || null;
    checkRegistrations(A.self());
    return null;
  },
  /** Read the catalog now, so that `definition` answers later. */
  prepare: () => checkRegistrations(A.self()),
  /** The tracked bag changed without a read. */
  refreshed(record) {
    const src = A.sourceOf(record.sessionId);
    if (src !== null && A.player(src) === record) for (const fn of refreshedHooks) fn(src, record);
  },
  /** `fn(src, record)` after each tracked bag read. */
  onRefreshed: (fn) => { refreshedHooks.push(fn); },
});
})();
