// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * Item-use handlers. Loads before server/items.js, which wires it to the
 * catalog, the bag and the exports.
 *
 * A resource registers one function per item it handles
 * (`FSX.inventory.onUse`); the catalog's `[items.<id>.use] handler` must
 * name that resource, which server/items.js checks at registration when
 * the catalog is known, again when it arrives, and at every dispatch.
 * Before the catalog is known several resources may claim an item: only
 * the one the catalog names is ever dispatched to, and `verify` drops the
 * others and tells each through its `refused` callback, so no early claim
 * can block the real handler. A
 * dispatch runs the handler with a context and waits for its one answer,
 * at most `timeoutMs`; a player has at most one use in flight. An answer
 * after the timeout, after the player left or after the handler's
 * resource stopped is dropped, and the requester hears OUTCOME_UNKNOWN,
 * STALE_SESSION or UNAVAILABLE instead. Errors are `{ code, message,
 * retry }`.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(function (root) {
  const ITEM = /^[A-Za-z0-9_.:-]{1,64}$/;
  /** A handler may play an animation or a progress bar first. */
  const TIMEOUT_MS = 30000;
  const MAX_PER_RESOURCE = 512;
  const MAX_REPLY_BYTES = 64 * 1024;

  const err = (code, message, retry) => ({ code, message, retry });

  /**
   * deps: `timers` { setTimeout, clearTimeout }; `mark(event, fields)`;
   * `clean(error)` a handler's error as the requester gets it; `size(v)`
   * bytes of a value as JSON.
   */
  function create(d) {
    // itemId -> Map(owner -> { fn, refused })
    const handlers = new Map();
    // src -> { owner, itemId, cb, timer }
    const flying = new Map();

    function held(itemId, owner) {
      const owners = handlers.get(itemId);
      return owners ? owners.get(owner) || null : null;
    }

    /**
     * `owner` handles `itemId` with `fn(ctx, respond)`; `refused(err)`,
     * optional, hears a later drop by `verify`.
     */
    function register(owner, itemId, fn, refused = null) {
      if (typeof itemId !== 'string' || !ITEM.test(itemId)) return err('INVALID_ARGUMENT', 'itemId must be an item ID', 'fix');
      if (typeof fn !== 'function') return err('INVALID_ARGUMENT', 'handler must be a function', 'fix');
      if (held(itemId, owner)) return err('INVALID_ARGUMENT', 'that item has a handler; dispose it first', 'fix');
      let count = 0;
      for (const owners of handlers.values()) if (owners.has(owner)) count++;
      if (count >= MAX_PER_RESOURCE) return err('OVERLOADED', 'too many item handlers for this resource', 'backoff');
      if (!handlers.has(itemId)) handlers.set(itemId, new Map());
      handlers.get(itemId).set(owner, { fn, refused: typeof refused === 'function' ? refused : null });
      return null;
    }

    /** Remove `owner`'s handler of `itemId`. Idempotent. */
    function unregister(owner, itemId) {
      const owners = handlers.get(itemId);
      if (!owners || !owners.delete(owner)) return false;
      if (owners.size === 0) handlers.delete(itemId);
      return true;
    }

    /**
     * Drop every handler `keep(itemId, owner)` refuses, telling its owner
     * `why`; returns `[itemId, owner]` pairs.
     */
    function verify(keep, why) {
      const gone = [];
      for (const [itemId, owners] of [...handlers]) {
        for (const [owner, h] of [...owners]) {
          if (keep(itemId, owner)) continue;
          unregister(owner, itemId);
          gone.push([itemId, owner]);
          if (h.refused) {
            try {
              h.refused(why);
            } catch {
              d.mark('uses.refused_failed', { itemId });
            }
          }
        }
      }
      return gone;
    }

    /** Call `cb(value, err)`; a throwing requester cannot stop the others. */
    function tell(cb, value, error) {
      try {
        cb(value, error);
      } catch {
        d.mark('uses.callback_failed', {});
      }
    }

    function settle(src) {
      const entry = flying.get(src);
      if (!entry) return null;
      flying.delete(src);
      d.timers.clearTimeout(entry.timer);
      return entry;
    }

    /**
     * Run `handlerResource`'s handler of `itemId` for player `src` with
     * `ctx`; `cb(value, err)` runs once. Returns a local refusal or null.
     */
    function dispatch(src, handlerResource, itemId, ctx, cb, timeoutMs = TIMEOUT_MS) {
      if (flying.has(src)) return err('NOT_READY', 'another item use is in progress for this player', 'refresh');
      const h = held(itemId, handlerResource);
      if (!h) return err('UNAVAILABLE', 'the resource that handles this item is not running', 'backoff');
      const entry = { owner: handlerResource, itemId, cb, timer: null };
      entry.timer = d.timers.setTimeout(() => {
        if (settle(src) === entry) {
          cb(null, err('OUTCOME_UNKNOWN', 'the item handler did not answer in time; it may have used the item, list the bag again', 'refresh'));
        }
      }, timeoutMs);
      if (entry.timer && typeof entry.timer.unref === 'function') entry.timer.unref();
      flying.set(src, entry);
      const respond = (value, error) => {
        if (flying.get(src) !== entry) return; // answered, timed out or gone
        settle(src);
        if (error !== undefined && error !== null) cb(null, d.clean(error));
        else if (d.size(value) > MAX_REPLY_BYTES) cb(null, err('UNAVAILABLE', 'the handler reply exceeds 64 KiB', 'backoff'));
        else cb(value === undefined ? null : value, null);
      };
      try {
        h.fn(ctx, respond);
      } catch {
        d.mark('uses.handler_failed', { itemId });
        respond(null, err('UNAVAILABLE', 'the item handler failed', 'backoff'));
      }
      return null;
    }

    /** A resource stopped: its handlers go and their uses in flight end. */
    function dropResource(owner) {
      for (const itemId of [...handlers.keys()]) unregister(owner, itemId);
      for (const [src, entry] of [...flying]) {
        if (entry.owner === owner) {
          settle(src);
          tell(entry.cb, null, err('UNAVAILABLE', 'the resource that handles this item stopped', 'backoff'));
        }
      }
    }

    /** The player left: a use in flight ends STALE_SESSION. */
    function dropPlayer(src) {
      const entry = settle(src);
      if (entry) tell(entry.cb, null, err('STALE_SESSION', 'the player left', 'refresh'));
    }

    return Object.freeze({
      register,
      unregister,
      verify,
      dispatch,
      dropResource,
      dropPlayer,
      owners: (itemId) => (handlers.has(itemId) ? [...handlers.get(itemId).keys()] : []),
      busy: (src) => flying.has(src),
    });
  }

  const api = Object.freeze({ ITEM, TIMEOUT_MS, MAX_PER_RESOURCE, create });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXUses = api;
})(globalThis);
