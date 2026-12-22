// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * Client-to-server RPC for the SDK. Loads before server/extensions.js, which
 * wires it to the network events.
 *
 * A server resource registers a handler by name (`FSX.rpc.register`); a
 * client calls it (`FSX.rpc.call`). Each request is checked before any
 * handler runs: a well-formed request ID and name, the player's token
 * bucket (burst 10, refill 5 per second), at most MAX_PENDING calls in
 * flight per player and a payload of at most 64 KiB as JSON. The handler
 * gets the runtime's source, never an identity from the payload, and
 * answers once; an answer after the call's timeout, after the player left
 * or after the handler's resource stopped is dropped. A reply larger than
 * 64 KiB becomes an error. Errors are `{ code, message, retry }`.
 *
 * The other way (`createAsk`), a server resource asks one player's client
 * (`FSX.rpc.ask`) and the client SDK of that same resource answers
 * (`FSX.rpc.handle`). Each ask has a fresh request ID, at most 64 KiB of
 * arguments, a timeout (default 10 s, at most 60 s) and at most
 * MAX_PENDING asks in flight per player and resource. Only the first
 * answer from the asked player for that request ID counts: a forged ID,
 * another player's answer, a second or a late answer is dropped and
 * counted. A reply larger than 64 KiB becomes an error. A player who leaves ends its asks with
 * STALE_SESSION; a resource that stops loses its asks without a callback.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(function (root) {
  const NAME = /^[A-Za-z0-9_.:-]{1,64}$/;
  const ID = /^[A-Za-z0-9_.:-]{1,96}$/;
  const CODE = /^[A-Z][A-Z0-9_]{0,63}$/;
  const RETRY = new Set(['fix', 'never', 'refresh', 'backoff', 'resolve', 'operator']);
  const MAX_BYTES = 64 * 1024;
  const BURST = 10;
  const REFILL_PER_S = 5;
  const DEFAULT_TIMEOUT_MS = 10000;
  const MAX_TIMEOUT_MS = 60000;
  /** Calls one player may have in flight. */
  const MAX_PENDING = 32;
  /** Registered names per resource. */
  const MAX_NAMES = 256;
  const MAX_MESSAGE = 256;

  const err = (code, message, retry) => ({ code, message, retry });

  /** Bytes of `value` as JSON, or Infinity when it has no JSON form. */
  function size(value) {
    try {
      const text = JSON.stringify(value === undefined ? null : value);
      return typeof text === 'string' ? Buffer.byteLength(text, 'utf8') : Infinity;
    } catch {
      return Infinity;
    }
  }

  /** A handler's error as the client gets it. */
  function cleanError(e) {
    if (e === null || typeof e !== 'object' || typeof e.code !== 'string' || !CODE.test(e.code)) {
      return err('UNAVAILABLE', 'the handler failed', 'backoff');
    }
    const message = typeof e.message === 'string' ? e.message.slice(0, MAX_MESSAGE) : '';
    return err(e.code, message, RETRY.has(e.retry) ? e.retry : 'never');
  }

  /**
   * deps: `reply(src, id, value, error)` sends the answer to the client;
   * `now()` in ms; `timers` { setTimeout, clearTimeout }; `mark(event,
   * fields)`.
   */
  function create(d) {
    // name -> { owner, handler }
    const handlers = new Map();
    // src -> { tokens, at }
    const buckets = new Map();
    // src -> Map(id -> { timer, owner })
    const pending = new Map();

    /** Take one token from the player's bucket, or the wait in ms. */
    function take(src) {
      const now = d.now();
      const b = buckets.get(src) || { tokens: BURST, at: now };
      b.tokens = Math.min(BURST, b.tokens + ((now - b.at) * REFILL_PER_S) / 1000);
      b.at = now;
      buckets.set(src, b);
      if (b.tokens >= 1) {
        b.tokens -= 1;
        return 0;
      }
      return Math.max(1, Math.ceil(((1 - b.tokens) * 1000) / REFILL_PER_S));
    }

    /** Register `handler(source, args, respond)` for `name` by `owner`. */
    function register(owner, name, handler) {
      if (typeof name !== 'string' || !NAME.test(name)) {
        return err('INVALID_ARGUMENT', 'name must be 1-64 of A-Z a-z 0-9 _ . : -', 'fix');
      }
      if (typeof handler !== 'function') return err('INVALID_ARGUMENT', 'handler must be a function', 'fix');
      const held = handlers.get(name);
      if (held) {
        return err('INVALID_ARGUMENT', held.owner === owner
          ? 'that RPC is registered; dispose it first'
          : 'another resource registered that RPC', 'fix');
      }
      let count = 0;
      for (const h of handlers.values()) if (h.owner === owner) count++;
      if (count >= MAX_NAMES) return err('OVERLOADED', 'too many RPCs for this resource', 'backoff');
      handlers.set(name, { owner, handler });
      return null;
    }

    /** Remove `owner`'s registration of `name`. Idempotent. */
    function unregister(owner, name) {
      const held = handlers.get(name);
      if (!held || held.owner !== owner) return false;
      handlers.delete(name);
      return true;
    }

    function settle(src, id) {
      const calls = pending.get(src);
      const entry = calls && calls.get(id);
      if (!entry) return null;
      calls.delete(id);
      if (calls.size === 0) pending.delete(src);
      d.timers.clearTimeout(entry.timer);
      return entry;
    }

    /**
     * One request from player `src`. Answers locally refused requests at
     * once; otherwise the handler answers through `respond`. Returns the
     * local refusal or null.
     */
    function request(src, id, name, args, timeoutMs) {
      if (!Number.isInteger(src) || src < 1) return err('INVALID_ARGUMENT', 'not a player', 'fix');
      // Without a usable ID there is nobody to answer.
      if (typeof id !== 'string' || !ID.test(id)) return err('INVALID_ARGUMENT', 'bad request ID', 'fix');
      const refuse = (e) => {
        d.reply(src, id, null, e);
        return e;
      };
      const wait = take(src);
      if (wait > 0) {
        const e = err('OVERLOADED', 'too many calls; slow down', 'backoff');
        e.retryAfterMs = wait;
        return refuse(e);
      }
      if (typeof name !== 'string' || !NAME.test(name)) return refuse(err('INVALID_ARGUMENT', 'bad RPC name', 'fix'));
      const calls = pending.get(src);
      if (calls && calls.has(id)) return refuse(err('INVALID_ARGUMENT', 'that request ID is in flight', 'fix'));
      if (calls && calls.size >= MAX_PENDING) return refuse(err('OVERLOADED', 'too many calls in flight', 'backoff'));
      if (size(args) > MAX_BYTES) return refuse(err('INVALID_ARGUMENT', 'the arguments exceed 64 KiB', 'fix'));
      const held = handlers.get(name);
      if (!held) return refuse(err('UNSUPPORTED', 'no such RPC', 'fix'));
      const ms = Number.isInteger(timeoutMs) && timeoutMs > 0 ? Math.min(timeoutMs, MAX_TIMEOUT_MS) : DEFAULT_TIMEOUT_MS;
      const entry = { owner: held.owner, timer: null };
      // The client gives up at its timeout; a later answer is dropped.
      entry.timer = d.timers.setTimeout(() => settle(src, id), ms);
      if (entry.timer && typeof entry.timer.unref === 'function') entry.timer.unref();
      if (!pending.has(src)) pending.set(src, new Map());
      pending.get(src).set(id, entry);
      const respond = (value, error) => {
        if (pending.get(src)?.get(id) !== entry) return; // answered, timed out or gone
        settle(src, id);
        if (error !== undefined && error !== null) {
          d.reply(src, id, null, cleanError(error));
        } else if (size(value) > MAX_BYTES) {
          d.reply(src, id, null, err('UNAVAILABLE', 'the reply exceeds 64 KiB', 'backoff'));
        } else {
          d.reply(src, id, value === undefined ? null : value, null);
        }
      };
      try {
        held.handler(src, args === undefined ? null : args, respond);
      } catch {
        d.mark('rpc.handler_failed', { name });
        respond(null, err('UNAVAILABLE', 'the handler failed', 'backoff'));
      }
      return null;
    }

    /** A resource stopped: its RPCs and their calls in flight end. */
    function dropResource(owner) {
      for (const [name, h] of handlers) if (h.owner === owner) handlers.delete(name);
      for (const [src, calls] of pending) {
        for (const [id, entry] of calls) {
          if (entry.owner === owner) {
            settle(src, id);
            d.reply(src, id, null, err('UNAVAILABLE', 'the resource stopped', 'backoff'));
          }
        }
      }
    }

    /** The player left: forget its calls and bucket. */
    function dropPlayer(src) {
      const calls = pending.get(src);
      if (calls) for (const id of [...calls.keys()]) settle(src, id);
      buckets.delete(src);
    }

    return Object.freeze({
      register,
      unregister,
      request,
      dropResource,
      dropPlayer,
      pending: (src) => (pending.get(src) ? pending.get(src).size : 0),
      names: () => [...handlers.keys()],
    });
  }

  /**
   * Server -> client asks. deps: `send(src, id, owner, name, args)` sends
   * the request to the client; `now()` in ms; `timers`; `mark(event,
   * fields)`; `newId()` a fresh request ID.
   */
  function createAsk(d) {
    // src -> Map(id -> { owner, cb, timer })
    const pending = new Map();
    let dropped = 0;

    function settle(src, id) {
      const asks = pending.get(src);
      const entry = asks && asks.get(id);
      if (!entry) return null;
      asks.delete(id);
      if (asks.size === 0) pending.delete(src);
      d.timers.clearTimeout(entry.timer);
      return entry;
    }

    /**
     * `owner` asks player `src` for `name` with `args`; `cb(value, err)`
     * runs once. Returns a local refusal (nothing sent) or null.
     */
    function ask(owner, src, name, args, timeoutMs, cb) {
      if (typeof cb !== 'function') return err('INVALID_ARGUMENT', 'a callback is required', 'fix');
      if (!Number.isInteger(src) || src < 1) return err('INVALID_ARGUMENT', 'source must be a player', 'fix');
      if (typeof name !== 'string' || !NAME.test(name)) return err('INVALID_ARGUMENT', 'name must be 1-64 of A-Z a-z 0-9 _ . : -', 'fix');
      if (size(args) > MAX_BYTES) return err('INVALID_ARGUMENT', 'the arguments exceed 64 KiB or have no JSON form', 'fix');
      const asks = pending.get(src);
      let mine = 0;
      if (asks) for (const e of asks.values()) if (e.owner === owner) mine++;
      if (mine >= MAX_PENDING) return err('OVERLOADED', 'too many asks in flight for this player from this resource', 'backoff');
      const ms = Number.isInteger(timeoutMs) && timeoutMs > 0 ? Math.min(timeoutMs, MAX_TIMEOUT_MS) : DEFAULT_TIMEOUT_MS;
      const id = d.newId();
      const entry = { owner, cb, timer: null };
      entry.timer = d.timers.setTimeout(() => {
        if (settle(src, id) === entry) cb(null, err('DEADLINE_EXCEEDED', 'the client did not answer in time', 'backoff'));
      }, ms);
      if (entry.timer && typeof entry.timer.unref === 'function') entry.timer.unref();
      if (!pending.has(src)) pending.set(src, new Map());
      pending.get(src).set(id, entry);
      d.send(src, id, owner, name, args === undefined ? null : args);
      return null;
    }

    /** An answer from player `src`; anything not awaited is dropped. */
    function reply(src, id, value, error) {
      const entry = typeof id === 'string' ? settle(src, id) : null;
      if (!entry) {
        dropped++;
        if (dropped === 1 || dropped % 100 === 0) d.mark('rpc.ask_unexpected', { source: src, count: dropped });
        return false;
      }
      if (error !== undefined && error !== null) entry.cb(null, cleanError(error));
      else if (size(value) > MAX_BYTES) entry.cb(null, err('INVALID_ARGUMENT', 'the reply exceeds 64 KiB', 'fix'));
      else entry.cb(value === undefined ? null : value, null);
      return true;
    }

    /** The player left: each of its asks ends STALE_SESSION. */
    function dropPlayer(src) {
      const asks = pending.get(src);
      if (!asks) return;
      for (const id of [...asks.keys()]) {
        const entry = settle(src, id);
        try {
          entry.cb(null, err('STALE_SESSION', 'the player left', 'refresh'));
        } catch {
          d.mark('rpc.ask_callback_failed', {});
        }
      }
    }

    /** A resource stopped: its asks end without a callback. */
    function dropResource(owner) {
      for (const [src, asks] of [...pending]) {
        for (const [id, entry] of [...asks]) if (entry.owner === owner) settle(src, id);
      }
    }

    return Object.freeze({
      ask,
      reply,
      dropPlayer,
      dropResource,
      pending: (src) => (pending.get(src) ? pending.get(src).size : 0),
      dropped: () => dropped,
    });
  }

  const api = Object.freeze({
    MAX_BYTES, BURST, REFILL_PER_S, DEFAULT_TIMEOUT_MS, MAX_TIMEOUT_MS, MAX_PENDING, size, cleanError, create, createAsk,
  });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXRpc = api;
})(globalThis);
