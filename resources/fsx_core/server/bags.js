// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * Bag reads for the item helpers and the client `inventory` field.
 * Loads before server/items.js, which wires it.
 *
 * `count` and `canCarry` work on one listed bag `{ version, slotLimit,
 * massLimitG, items }` and the catalog's item definitions. `canCarry`
 * plans as the core places a grant or a purchase (fsx-domain
 * `Contents::place`): the mass limit first, then free room in partial
 * stacks of the item in slot order, then empty slots; a unique item takes
 * one empty slot per unit. It is advice: the core decides at the write.
 *
 * `createCache` keeps the listed bag of each tracked player. A player is
 * read again on the next turn after `touch` (its view's `inventory` field
 * changed, or a call that changes bags committed for it); reads of one
 * player never overlap, and a touch during a read reads again after it.
 * `get` answers only a bag that no touch has outdated and the last read
 * produced. A failed read keeps the last bag for `last` and is tried again
 * after RETRY_MS, at most RETRIES times, unless the error is definite.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(function (root) {
  const MAX_QUANTITY = 1000000;
  const RETRY_MS = 1000;
  const RETRIES = 3;
  const DEFINITE = new Set(['FORBIDDEN', 'UNSUPPORTED', 'INVALID_ARGUMENT', 'STALE_SESSION']);

  /** Units of `itemId` across the bag's stacks. */
  function count(bag, itemId) {
    let n = 0;
    for (const s of bag.items) if (s.itemId === itemId) n += s.quantity;
    return n;
  }

  /** The units of every item in the bag, by item ID. */
  function counts(bag) {
    const out = {};
    for (const s of bag.items) out[s.itemId] = (out[s.itemId] || 0) + s.quantity;
    return out;
  }

  /** The bag's mass in grams from the catalog, or null when an item is unknown. */
  function massOf(bag, defs) {
    let g = 0;
    for (const s of bag.items) {
      const def = defs.get(s.itemId);
      if (!def) return null;
      g += def.massG * s.quantity;
    }
    return g;
  }

  /**
   * Whether `quantity` units of the item `def` fit in `bag`, whose mass is
   * `mass` grams.
   */
  function canCarry(bag, def, quantity, mass) {
    if (mass + def.massG * quantity > bag.massLimitG) return false;
    const used = new Set(bag.items.map((s) => s.slot));
    const free = Math.max(0, bag.slotLimit - used.size);
    if (def.unique) return quantity <= free;
    const limit = Math.max(1, def.stackLimit);
    let left = quantity;
    for (const s of bag.items) {
      if (s.itemId === def.id && s.quantity < limit) left -= limit - s.quantity;
    }
    return left <= 0 || Math.ceil(left / limit) <= free;
  }

  /**
   * deps: `read(record, cb(bag, err))` lists every page of a player's
   * bag; `schedule(fn)` runs on the next turn; `refreshed(record, bag,
   * err)` after each read; `timers` { setTimeout, clearTimeout } for
   * retries.
   */
  function createCache(d) {
    // record -> { bag, ok, dirty, busy, failures, retry }
    const entries = new Map();
    let due = null;

    function run(record, e) {
      e.busy = true;
      e.dirty = false;
      d.read(record, (bag, error) => {
        e.busy = false;
        if (entries.get(record) !== e) return; // forgotten meanwhile
        e.ok = !error;
        if (error) {
          e.failures++;
          if (!e.dirty && !DEFINITE.has(error.code) && e.failures <= RETRIES && d.timers) {
            e.retry = d.timers.setTimeout(() => { e.retry = null; if (entries.get(record) === e) touch(record); }, RETRY_MS * e.failures);
          }
        } else {
          e.bag = bag;
          e.failures = 0;
        }
        if (e.dirty) return touch(record);
        d.refreshed(record, e.bag, error || null);
        return undefined;
      });
    }

    function touch(record) {
      let e = entries.get(record);
      if (!e) {
        e = { bag: null, ok: false, dirty: true, busy: false, failures: 0, retry: null };
        entries.set(record, e);
      }
      e.dirty = true;
      if (e.retry !== null && d.timers) {
        d.timers.clearTimeout(e.retry);
        e.retry = null;
      }
      if (e.busy) return;
      if (due === null) {
        const batch = new Set();
        due = batch;
        d.schedule(() => {
          if (due === batch) due = null;
          for (const r of batch) {
            const entry = entries.get(r);
            if (entry && entry.dirty && !entry.busy) run(r, entry);
          }
        });
      }
      due.add(record);
    }

    return Object.freeze({
      touch,
      /** The bag of a record when no touch has outdated it, else null. */
      get(record) {
        const e = entries.get(record);
        return e && e.ok && !e.dirty && !e.busy ? e.bag : null;
      },
      /** Keep `bag` as the current one of a record whose bag is known. */
      put(record, bag) {
        const e = entries.get(record);
        if (e && e.ok && !e.dirty && !e.busy) e.bag = bag;
      },
      /** The last bag read, even if a newer read is due, or null. */
      last: (record) => (entries.has(record) ? entries.get(record).bag : null),
      forget: (record) => {
        const e = entries.get(record);
        if (e && e.retry !== null && d.timers) d.timers.clearTimeout(e.retry);
        entries.delete(record);
        if (due) due.delete(record);
      },
      clear: () => {
        for (const e of entries.values()) if (e.retry !== null && d.timers) d.timers.clearTimeout(e.retry);
        entries.clear();
        due = null;
      },
      size: () => entries.size,
    });
  }

  const api = Object.freeze({ MAX_QUANTITY, RETRY_MS, RETRIES, count, counts, massOf, canCarry, createCache });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXBags = api;
})(globalThis);
