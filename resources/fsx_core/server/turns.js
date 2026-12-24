// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * `soon(fn)`: run `fn` on the game thread as soon as possible.
 *
 * FXServer runs a resource's scripts 20 times a second, so a plain
 * setImmediate waits up to 50 ms. ScheduleResourceTick asks for a turn at
 * once. A request made while a turn is running can be missed, so it is
 * repeated until the turn has come; the server's own turn comes anyway.
 */
(function (root) {
  const RETRY_MS = 1;
  const MAX_TRIES = 50;

  /**
   * `immediate(fn)` runs `fn` on the next turn, `wake()` asks for a turn and
   * `later(fn, ms)` is a timer that does not wait for a turn.
   */
  function create({ immediate, wake, later }) {
    return function soon(fn) {
      let waiting = true;
      let tries = 0;
      immediate(() => {
        waiting = false;
        fn();
      });
      const nudge = () => {
        if (!waiting) return;
        wake();
        tries += 1;
        if (tries < MAX_TRIES) later(nudge, RETRY_MS);
      };
      nudge();
    };
  }

  /** The game thread's own `soon`; a plain setImmediate outside FXServer. */
  function gameThread() {
    if (typeof ScheduleResourceTick !== 'function') return setImmediate;
    const name = GetCurrentResourceName();
    return create({
      immediate: setImmediate,
      wake: () => ScheduleResourceTick(name),
      later: require('node:timers').setTimeout,
    });
  }

  const api = Object.freeze({ RETRY_MS, MAX_TRIES, create, soon: gameThread() });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXTurns = api;
})(globalThis);
