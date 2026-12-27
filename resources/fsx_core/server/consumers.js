// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * The consumer registry of the fsx_core adapter (`register` and `retire`).
 * Loads before server/adapter.js.
 *
 * Each start of a consumer resource is one instance with a fresh ID,
 * registered with the core and retired when the resource stops. The Lua
 * SDK announces its resource when it loads and again when fsx_core starts
 * (the fsxRegister export), so registration does not wait for a first
 * call, and every known instance registers again whenever the link becomes
 * active. A call made while its resource's registration is in flight waits
 * for the answer, at most `waitMs`, instead of being refused NOT_READY. A
 * definite refusal (FORBIDDEN, UNSUPPORTED) is sticky until the resource
 * restarts and never waits. A registration answers the resource's grants
 * and, when it has a stash filter, the stashes it may open.
 *
 * Waiters run in arrival order from the link's scheduler or a timer on the
 * game thread, never inline in the export that queued them.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(function (root) {
  /** The registration's sorted stash IDs; absent means none. */
  function stashList(list) {
    return Array.isArray(list) && list.every((s) => typeof s === 'string') ? Object.freeze(list.slice()) : [];
  }

  function dataReadList(list) {
    return Array.isArray(list) && list.every((s) => typeof s === 'string') ? Object.freeze(list.slice()) : [];
  }

  /**
   * Options: `request(name, entry, cb)` sends one register request and
   * returns a local refusal or null; `active()` tells whether the link is
   * active; `newInstance()` mints an instance ID; `mark(event, fields)`
   * logs; `timers` is { setTimeout, clearTimeout }; `attempts` bounds the
   * retries of one registration and `backoff(n)` spaces them; `transient`
   * holds the local refusal codes worth a retry; `waitMs` bounds a wait;
   * `denied(name, error)`, optional, hears each definite refusal;
   * `ready(name, entry, done)`, optional, runs before a successful
   * registration settles and calls `done()` once.
   */
  function create(o) {
    const { request, active, newInstance, mark, timers, backoff, transient } = o;
    const consumers = new Map();

    function fresh() {
      return {
        instance: newInstance(),
        grants: [],
        // Stash IDs this resource may open: `inventory.container` for a
        // stash reaches it only if listed here.
        stashes: [],
        // Other namespaces this resource may read via data.get or receive
        // `character.data` hints for.
        dataRead: [],
        decides: [],
        registered: false,
        denied: null,
        attempts: 0,
        // A register request, or its retry, is outstanding.
        registering: false,
        // Bumped by each registration and link loss, so an older retry stops.
        round: 0,
        // Calls and fsxRegister callbacks waiting for the registration.
        waiters: [],
      };
    }

    /**
     * Run every waiter once, in arrival order: the registration settled or
     * the link went down. A throwing caller cannot stop the ones after it.
     */
    function release(name, entry) {
      const waiters = entry.waiters;
      entry.waiters = [];
      for (const w of waiters) {
        timers.clearTimeout(w.timer);
        try {
          w.run();
        } catch {
          mark('register.waiter_failed', { resource: name });
        }
      }
    }

    /**
     * Run `run` once `entry`'s registration settles, or `expired` after
     * `waitMs`. Neither runs once the instance has stopped.
     */
    function whenRegistered(name, entry, run, expired) {
      const live = () => consumers.get(name) === entry;
      const waiter = { timer: null, run: () => { if (live()) run(); } };
      waiter.timer = timers.setTimeout(() => {
        const i = entry.waiters.indexOf(waiter);
        if (i < 0) return;
        entry.waiters.splice(i, 1);
        if (live()) expired();
      }, o.waitMs);
      entry.waiters.push(waiter);
    }

    function register(name, entry) {
      const round = ++entry.round;
      entry.registering = true;
      const mine = () => consumers.get(name) === entry && entry.round === round;
      const settle = () => {
        entry.registering = false;
        release(name, entry);
      };
      const again = () => {
        if (entry.attempts++ >= o.attempts) return settle();
        timers.setTimeout(() => {
          if (mine() && active()) register(name, entry);
        }, backoff(entry.attempts));
      };
      const refused = request(name, entry, (r) => {
        if (!mine()) return;
        if (!r.error) {
          entry.grants = r.value.grants;
          entry.stashes = stashList(r.value.stashes);
          entry.dataRead = dataReadList(r.value.dataRead);
          // Methods the adapter may answer itself for it.
          entry.decides = dataReadList(r.value.decides);
          mark('register', { resource: name, ok: true });
          // `ready`, when given, loads what this registration needs first
          // (the group catalog); the registration settles after.
          const done = () => {
            if (!mine()) return;
            entry.registered = true;
            settle();
          };
          if (typeof o.ready === 'function') o.ready(name, entry, done);
          else done();
          return;
        }
        mark('register', { resource: name, ok: false, code: r.error.code });
        if (r.error.code === 'FORBIDDEN' || r.error.code === 'UNSUPPORTED') {
          entry.denied = r.error; // sticky until the resource restarts
          if (typeof o.denied === 'function') {
            try {
              o.denied(name, r.error);
            } catch {
              mark('register.denied_hook_failed', { resource: name });
            }
          }
          settle();
        } else {
          again();
        }
      });
      if (refused && transient.has(refused.code)) again();
      else if (refused) settle();
    }

    /**
     * The entry for `name`, made on first sight. A resource without a
     * registration under way, a first call or one whose retries ran out,
     * starts registering while the link is active.
     */
    function ensure(name) {
      let entry = consumers.get(name);
      if (!entry) {
        entry = fresh();
        consumers.set(name, entry);
      }
      if (active() && !entry.registered && !entry.denied && !entry.registering) {
        entry.attempts = 0;
        register(name, entry);
      }
      return entry;
    }

    /**
     * A registration as the SDK sees it. 'failed': the last registration
     * ran out of retries; the resource's next call starts another.
     */
    function state(entry) {
      if (entry.denied) return 'denied';
      if (entry.registered) return 'registered';
      if (!active()) return 'unavailable';
      return entry.registering ? 'pending' : 'failed';
    }

    /**
     * The fsxRegister export: the Lua SDK announces its resource when it
     * loads and again when fsx_core starts, so registration never waits for
     * a first call. Returns 'registered', 'pending', 'denied', 'failed'
     * or 'unavailable' (no link yet: it registers when the link becomes
     * active); the export refuses a call with no identifiable caller as
     * FORBIDDEN instead. With `cb`, a pending registration calls cb(state)
     * once, from a later turn, when it settles or after `waitMs`. Any other
     * state never calls it.
     */
    function announce(name, entry, cb) {
      const now = state(entry);
      if (now === 'pending' && typeof cb === 'function') {
        const done = () => cb(state(entry));
        whenRegistered(name, entry, done, done);
      }
      return now;
    }

    /** A new link starts with empty registries on the core: register all. */
    function linkUp() {
      for (const [name, entry] of consumers) {
        entry.registered = false;
        entry.denied = null;
        entry.attempts = 0;
        register(name, entry);
      }
    }

    /** The link is gone: nothing is registered, and every waiter runs. */
    function linkDown() {
      for (const [name, entry] of consumers) {
        entry.registered = false;
        entry.registering = false;
        entry.round++;
        release(name, entry);
      }
    }

    /** A resource stopped: forget its instance and return it, or null. */
    function stopped(name) {
      const entry = consumers.get(name);
      if (!entry) return null;
      consumers.delete(name);
      for (const w of entry.waiters) timers.clearTimeout(w.timer);
      entry.waiters = [];
      return entry;
    }

    return Object.freeze({ get: (name) => consumers.get(name), ensure, announce, whenRegistered, linkUp, linkDown, stopped });
  }

  /** The core's refusal of a resource without a `[resources.<name>]` table. */
  const NOT_CONFIGURED = 'the resource is not configured for this world';

  /**
   * A `denied` hook that tells the owner, once per resource name, how to
   * approve a resource that asks for FSX access and has none.
   * `declares(name)` tells whether its fxmanifest.lua declares fsx_grants;
   * `print(line)` writes the console. The refusal itself is unchanged.
   */
  function accessHint(declares, print) {
    const told = new Set();
    return (name, error) => {
      if (!error || error.code !== 'FORBIDDEN' || error.message !== NOT_CONFIGURED) return;
      if (told.has(name) || !declares(name)) return;
      told.add(name);
      print(
        `[fsx] ${name} asks for FSX access and has none. Review and approve it: ` +
          'fsx-server resources sync --config <path> --resources <path> (then restart the core)',
      );
    };
  }

  const api = Object.freeze({ create, accessHint, NOT_CONFIGURED });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXConsumers = api;
})(globalThis);
