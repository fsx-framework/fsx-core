// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * The connection queue. Loads before server/extensions.js, which hands it
 * each connection the gate admitted (server/gate.js, after every gate step)
 * when `fsx_queue` is on.
 *
 * - Slots: `sv_maxclients` minus joined players, connections admitted but
 *   not joined yet (each for at most PENDING_MS) and grace reservations.
 * - A connection takes a free slot at once while nobody waits; otherwise
 *   it waits in the queue, deferred, with a card showing its position.
 * - Order: priority first, then arrival. Priority is the highest `n` of
 *   the ACE `fsx.queue.<n>` (1-100) a player holds, or `fsx_queue_staff`
 *   for a staff role from the ban check, whichever is higher.
 * - Grace: a player who leaves keeps a reserved slot for
 *   `fsx_queue_grace_s`; reconnecting in time it skips the queue.
 * - A waiting player who closes the game (no endpoint any more) leaves the
 *   queue at the next tick. The queue holds at most `fsx_queue_max`.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(function (root) {
  const TICK_MS = 1000;
  /** How long an admitted connection holds its slot before it joins. */
  const PENDING_MS = 120000;
  /** Cards are refreshed when the position changes, or this often. */
  const CARD_MS = 5000;
  const MAX_PRIORITY = 100;
  const TEXT = Object.freeze({
    full: 'The queue is full. Try again later.',
    replaced: 'This account connected again; this place in the queue was given up.',
    title: 'Waiting for a free slot',
    position: (p, n) => `You are ${p} of ${n} in the queue.`,
    priority: (n) => `Priority ${n}`,
    waited: (s) => `Waiting ${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`,
  });

  const on = (v) => /^(1|true|yes|on)$/i.test(String(v || '').trim());

  function bounded(v, fallback, min, max) {
    const n = Number(v);
    return v !== '' && Number.isInteger(n) ? Math.min(max, Math.max(min, n)) : fallback;
  }

  /** The queue policy from ConVars, `read(name, fallback)` returning strings. */
  function policy(read) {
    return Object.freeze({
      on: on(read('fsx_queue', '0')),
      graceMs: bounded(read('fsx_queue_grace_s', ''), 120, 0, 3600) * 1000,
      staffPriority: bounded(read('fsx_queue_staff', ''), MAX_PRIORITY, 0, MAX_PRIORITY),
      max: bounded(read('fsx_queue_max', ''), 1000, 1, 10000),
    });
  }

  /** An adaptive card for a waiting player. */
  function card(position, size, priority, waitedS) {
    const body = [
      { type: 'TextBlock', text: TEXT.title, weight: 'Bolder', size: 'Medium' },
      { type: 'TextBlock', text: TEXT.position(position, size), wrap: true },
      { type: 'TextBlock', text: TEXT.waited(waitedS), isSubtle: true },
    ];
    if (priority > 0) body.push({ type: 'TextBlock', text: TEXT.priority(priority), isSubtle: true });
    return JSON.stringify({ type: 'AdaptiveCard', version: '1.0', $schema: 'http://adaptivecards.io/schemas/adaptive-card.json', body });
  }

  /**
   * deps: `policy()`, `maxPlayers()`, `joined()` joined player count,
   * `present(temp)` whether a connecting player is still there,
   * `ace(temp, name)`, `now()`, `timers`, `mark(event, fields)`.
   */
  function create(d) {
    // Waiting entries, in no particular order: { temp, license, priority,
    // seq, at, deferrals, release, shown, shownAt }
    let waiting = [];
    // license -> until (admitted, not joined yet)
    const pending = new Map();
    // license -> until (left recently: a reserved slot)
    const grace = new Map();
    let seq = 0;
    let timer = null;

    function expire(now) {
      for (const [k, until] of pending) if (until <= now) pending.delete(k);
      for (const [k, until] of grace) if (until <= now) grace.delete(k);
    }

    function free() {
      return d.maxPlayers() - d.joined() - pending.size - grace.size;
    }

    function order(a, b) {
      return b.priority - a.priority || a.seq - b.seq;
    }

    /** The priority of a connecting player: its best `fsx.queue.<n>`, or staff. */
    function priority(temp, roles) {
      let best = Array.isArray(roles) && roles.length > 0 ? d.policy().staffPriority : 0;
      for (let n = MAX_PRIORITY; n > best; n--) {
        if (d.ace(temp, `fsx.queue.${n}`)) {
          best = n;
          break;
        }
      }
      return best;
    }

    function admit(entry, why) {
      pending.set(entry.license, d.now() + PENDING_MS);
      d.mark('queue.admitted', { source: entry.temp, why, waitedMs: d.now() - entry.at });
      entry.release(null);
    }

    function show(entry, position, now) {
      if (entry.shown === position && now - entry.shownAt < CARD_MS) return;
      entry.shown = position;
      entry.shownAt = now;
      const waitedS = Math.floor((now - entry.at) / 1000);
      try {
        if (typeof entry.deferrals.presentCard === 'function') {
          entry.deferrals.presentCard(card(position, waiting.length, entry.priority, waitedS));
        } else if (typeof entry.deferrals.update === 'function') {
          entry.deferrals.update(TEXT.position(position, waiting.length));
        }
      } catch {
        // The card is a courtesy.
      }
    }

    function pump() {
      const now = d.now();
      expire(now);
      waiting = waiting.filter((e) => {
        if (d.present(e.temp)) return true;
        d.mark('queue.left', { source: e.temp });
        return false;
      });
      waiting.sort(order);
      while (waiting.length > 0 && free() > 0) admit(waiting.shift(), 'slot');
      waiting.forEach((e, i) => show(e, i + 1, now));
      arm();
    }

    function arm() {
      if (timer !== null) return;
      if (waiting.length === 0 && pending.size === 0 && grace.size === 0) return;
      timer = d.timers.setTimeout(() => {
        timer = null;
        pump();
      }, TICK_MS);
    }

    /**
     * Take an admitted connection: `release(reason)` admits it (null) or
     * refuses it (text), exactly once. Returns false when the queue is off
     * and the caller admits it itself.
     */
    function hold(temp, license, roles, deferrals, release) {
      const p = d.policy();
      if (!p.on) return false;
      const now = d.now();
      expire(now);
      const entry = { temp, license, priority: 0, seq: ++seq, at: now, deferrals, release, shown: 0, shownAt: 0 };
      // A reconnect in grace takes its own reserved slot.
      if (grace.delete(license)) {
        admit(entry, 'grace');
        arm();
        return true;
      }
      // One wait per account: a second connection replaces the first.
      waiting = waiting.filter((e) => {
        if (e.license !== license) return true;
        e.release(TEXT.replaced);
        return false;
      });
      if (waiting.length === 0 && free() > 0) {
        admit(entry, 'slot');
        arm();
        return true;
      }
      if (waiting.length >= p.max) {
        d.mark('queue.full', { source: temp });
        release(TEXT.full);
        return true;
      }
      entry.priority = priority(temp, roles);
      waiting.push(entry);
      waiting.sort(order);
      d.mark('queue.waiting', { source: temp, priority: entry.priority, position: waiting.indexOf(entry) + 1 });
      waiting.forEach((e, i) => show(e, i + 1, now));
      arm();
      return true;
    }

    /** A player joined: its admitted slot is now a joined one. */
    function joined(license) {
      pending.delete(license);
    }

    /** A player left: a grace slot when grace is on. Frees a slot either way. */
    function dropped(license) {
      const p = d.policy();
      if (p.on && p.graceMs > 0 && typeof license === 'string') grace.set(license, d.now() + p.graceMs);
      if (timer === null) {
        timer = d.timers.setTimeout(() => {
          timer = null;
          pump();
        }, 0);
      }
    }

    return Object.freeze({
      hold,
      joined,
      dropped,
      priority,
      free,
      size: () => waiting.length,
      positions: () => [...waiting].sort(order).map((e) => e.temp),
      reserved: () => grace.size,
      pending: () => pending.size,
    });
  }

  const api = Object.freeze({ TEXT, PENDING_MS, TICK_MS, MAX_PRIORITY, policy, card, create });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXQueue = api;
})(globalThis);
