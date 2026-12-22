// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * Client fan-out and game-event rate limits. Loads before server/platform.js,
 * which wires both to FXServer.
 *
 * `trigger` is FSX.triggerClients: one event with one argument list to
 * many players. The arguments cross the export once and are checked once
 * (at most MAX_BYTES as JSON); the targets are deduplicated and limited to
 * joined players; when they are every joined player the event goes out
 * once, to -1. Otherwise sends go out BATCH per scheduler turn, so a
 * large fan-out never stalls one server frame.
 *
 * `limits` is the game-event limiter: per event name a token bucket per
 * player (`burst`, refilled `perSecond`), from the ConVar
 * `fsx_event_limits` ("explosionEvent=5/1, ptFxEvent=20/5"). An event over
 * its limit is dropped (the wiring cancels it, which stops FXServer
 * routing a game event) and counted; drops are reported per player and
 * event at most once per REPORT_MS, with the count since the last report.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(function (root) {
  const EVENT = /^[A-Za-z0-9_.:@/-]{1,128}$/;
  const MAX_BYTES = 65536;
  const MAX_TARGETS = 2048;
  const BATCH = 64;
  const REPORT_MS = 60000;
  const MAX_LIMITS = 64;

  const err = (code, message, retry) => ({ code, message, retry });

  /** deps: `send(event, target, args)`, `online()` joined sources, `schedule(fn)`. */
  function create(d) {
    /** Send `event` with `args` to `sources` (or -1): `[count, null]` or `[null, err]`. */
    function trigger(event, sources, args) {
      if (typeof event !== 'string' || !EVENT.test(event)) return [null, err('INVALID_ARGUMENT', 'event must be 1-128 of A-Z a-z 0-9 _ . : @ / -', 'fix')];
      const list = args === undefined || args === null ? [] : args;
      if (!Array.isArray(list)) return [null, err('INVALID_ARGUMENT', 'args must be a list', 'fix')];
      let text;
      try {
        text = JSON.stringify(list);
      } catch {
        text = null;
      }
      if (typeof text !== 'string' || Buffer.byteLength(text) > MAX_BYTES) {
        return [null, err('INVALID_ARGUMENT', 'args exceed 64 KiB or have no JSON form', 'fix')];
      }
      const online = d.online();
      let targets;
      if (sources === -1) {
        targets = online;
      } else {
        if (!Array.isArray(sources) || sources.length > MAX_TARGETS) {
          return [null, err('INVALID_ARGUMENT', 'sources must be -1 or a list of at most 2048 server IDs', 'fix')];
        }
        const joined = new Set(online);
        const seen = new Set();
        targets = [];
        for (const s of sources) {
          if (Number.isInteger(s) && joined.has(s) && !seen.has(s)) {
            seen.add(s);
            targets.push(s);
          }
        }
      }
      if (targets.length === 0) return [0, null];
      if (targets.length === online.length && online.length > 1) {
        d.send(event, -1, list);
        return [targets.length, null];
      }
      const pump = (from) => {
        const joined = new Set(d.online());
        for (const s of targets.slice(from, from + BATCH)) if (joined.has(s)) d.send(event, s, list);
        if (from + BATCH < targets.length) d.schedule(() => pump(from + BATCH));
      };
      pump(0);
      return [targets.length, null];
    }

    return Object.freeze({ trigger });
  }

  /** `fsx_event_limits` as a Map(event -> { burst, perSecond }); problems go to `problems`. */
  function parseLimits(text, problems = []) {
    const out = new Map();
    for (const entry of String(text || '').split(/[\s,;]+/).filter((w) => w !== '')) {
      const m = /^([A-Za-z0-9_.:@/-]{1,128})=(\d{1,6})\/(\d{1,6}(?:\.\d{1,3})?)$/.exec(entry);
      const burst = m ? Number(m[2]) : 0;
      const perSecond = m ? Number(m[3]) : 0;
      if (!m || burst < 1 || !(perSecond > 0)) {
        problems.push('fsx_event_limits holds an entry that is not event=burst/perSecond');
        continue;
      }
      if (out.size >= MAX_LIMITS) {
        problems.push('fsx_event_limits holds more than 64 events');
        break;
      }
      out.set(m[1], Object.freeze({ burst, perSecond }));
    }
    return out;
  }

  /**
   * deps: `limits` from parseLimits, `now()`, `report(event, src,
   * dropped)` for each due report.
   */
  function limiter(d) {
    // src -> Map(event -> { tokens, at, dropped, reported }), each map in
    // first-use order, so a player who leaves is forgotten without a scan.
    const players = new Map();
    const totals = new Map();

    /** Whether `src` may send `event` now; false drops it and counts it. */
    function allow(event, src) {
      const limit = d.limits.get(event);
      if (!limit) return true;
      const now = d.now();
      let mine = players.get(src);
      if (!mine) {
        mine = new Map();
        players.set(src, mine);
      }
      let b = mine.get(event);
      if (!b) {
        b = { tokens: limit.burst, at: now, dropped: 0, reported: -Infinity };
        mine.set(event, b);
      }
      b.tokens = Math.min(limit.burst, b.tokens + ((now - b.at) / 1000) * limit.perSecond);
      b.at = now;
      if (b.tokens >= 1) {
        b.tokens -= 1;
        return true;
      }
      b.dropped += 1;
      totals.set(event, (totals.get(event) || 0) + 1);
      if (now - b.reported >= REPORT_MS) {
        d.report(event, src, b.dropped);
        b.reported = now;
        b.dropped = 0;
      }
      return false;
    }

    /** A player left: report what is unreported and forget its buckets. */
    function dropPlayer(src) {
      const mine = players.get(src);
      if (!mine) return;
      players.delete(src);
      for (const [event, b] of mine) if (b.dropped > 0) d.report(event, src, b.dropped);
    }

    return Object.freeze({
      allow,
      dropPlayer,
      events: () => [...d.limits.keys()],
      dropped: (event) => totals.get(event) || 0,
    });
  }

  const api = Object.freeze({ MAX_BYTES, MAX_TARGETS, BATCH, REPORT_MS, create, parseLimits, limiter });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXFanout = api;
})(globalThis);
