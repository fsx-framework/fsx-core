// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * Resource-scoped event delivery for the fsx_core adapter. Loads before
 * server/adapter.js.
 *
 * Each consumer resource instance has its registrations and one bounded
 * queue of pending notices, delivered from the game scheduler a bounded
 * number per turn. On overflow the queued hints are replaced by a single
 * `observer.reset` notice: the resource rereads the views it still needs.
 * A retired instance receives nothing more. Handlers get copied payloads
 * and a throwing handler cannot stall other resources.
 *
 * A call callback can wait behind the notices queued before its result
 * (`after`): a container call's `inventory.container` notices, a vehicle
 * call's `vehicle.changed` notices, an invoice call's `invoice.changed`
 * notices and a money call's `money.changed` notices, which the core sends
 * ahead of its result, reach the handlers first. Overflow keeps
 * a waiting callback in its place behind the reset notice.
 */
(function (root) {
  const W = root.FSXWire
    || (typeof module === 'object' && module && typeof require === 'function' ? require('./wire.js') : null);
  // Each handler gets its own detached copy. Without server/wire.js, a
  // JSON round trip gives the same result.
  const copy = W ? W.detach : (v) => JSON.parse(JSON.stringify(v));
  const MAX_REGISTRATIONS = 128;
  const MAX_QUEUED = 256;
  const DELIVER_PER_TURN = 64;
  const NAMES = Object.freeze([
    'player.loaded', 'player.resynced', 'player.changed', 'player.closed', 'core.availability', 'observer.reset',
    'inventory.container', 'character.data', 'vehicle.changed', 'money.payroll', 'invoice.changed',
    'world.data', 'money.changed',
    'vehicle.spawned', 'vehicle.despawned',
    'license.changed', 'character.created', 'character.deleted',
    'server.shutdown',
  ]);

  function safely(fn) {
    try {
      fn();
    } catch {
      // A throwing handler cannot stall other resources' notices.
    }
  }

  /**
   * `live(name, instance)` tells whether that resource instance is still
   * the registered one; `schedule` runs a callback on the game thread.
   */
  function create({ live, schedule = setImmediate }) {
    let nextId = 0;
    // resource -> { instance, subs: Map<id, sub>, byEvent, queue, hints, reset, scheduled }
    // `byEvent` holds the same registrations by event name, each map in
    // registration order, so an emission visits only its own event's
    // registrations. `queue` holds notices `{ sub, payload }` and waiting
    // callbacks `{ after }` in order; `hints` counts the notices.
    const observers = new Map();

    function observerFor(name, instance) {
      let o = observers.get(name);
      if (!o || o.instance !== instance) {
        o = { instance, subs: new Map(), byEvent: new Map(), queue: [], hints: 0, reset: false, scheduled: false };
        observers.set(name, o);
      }
      return o;
    }

    /** Forget registration `id` of `o` in both maps. */
    function unlink(o, id) {
      const sub = o.subs.get(id);
      if (!sub) return false;
      o.subs.delete(id);
      const same = o.byEvent.get(sub.event);
      if (same) {
        same.delete(id);
        if (same.size === 0) o.byEvent.delete(sub.event);
      }
      return true;
    }

    /** Deliver queued notices for one resource, a bounded number per turn. */
    function drain(name, o) {
      o.scheduled = false;
      if (observers.get(name) !== o) return; // retired
      if (!live(name, o.instance)) {
        // Refused: it hears nothing, but a waiting callback still runs
        // (each checks its own instance).
        const waiting = o.queue.filter((item) => item.after);
        o.queue = o.queue.filter((item) => !item.after);
        for (const item of waiting) safely(item.after);
        return;
      }
      if (o.reset) {
        o.reset = false;
        const resets = o.byEvent.get('observer.reset');
        if (resets) for (const sub of resets.values()) safely(() => sub.handler({}));
      }
      let n = 0;
      while (o.queue.length > 0 && n < DELIVER_PER_TURN) {
        const item = o.queue.shift();
        n++;
        if (item.after) {
          safely(item.after);
          continue;
        }
        o.hints--;
        const { sub, payload } = item;
        if (o.subs.has(sub.id)) safely(() => sub.handler(copy(payload)));
      }
      if (o.queue.length > 0) wake(name, o);
    }

    function wake(name, o) {
      if (!o.scheduled) {
        o.scheduled = true;
        schedule(() => drain(name, o));
      }
    }

    /**
     * Queue `event` for every registration of every live resource.
     * `payloadFor(sub, resource)` returns that registration's payload, or
     * null to skip it.
     */
    function emit(event, payloadFor) {
      for (const [name, o] of observers) {
        const same = o.byEvent.get(event);
        if (!same) continue;
        for (const sub of same.values()) {
          const payload = payloadFor(sub, name);
          if (payload === null || payload === undefined) continue;
          if (o.hints >= MAX_QUEUED) {
            // Overflow: drop the hints and tell the resource to reread
            // instead. Waiting callbacks keep their order.
            o.queue = o.queue.filter((item) => item.after);
            o.hints = 0;
            o.reset = true;
          } else {
            o.queue.push({ sub, payload });
            o.hints++;
          }
          wake(name, o);
        }
      }
    }

    /**
     * Run `fn` once every notice queued so far for this resource instance
     * has been delivered: at once when none is pending. Never for an
     * instance retired meanwhile.
     */
    function after(name, instance, fn) {
      const o = observers.get(name);
      if (!o || o.instance !== instance || (o.queue.length === 0 && !o.reset)) {
        fn();
        return;
      }
      o.queue.push({ after: fn });
      wake(name, o);
    }

    /** Add a registration; returns its ID, or null when the resource is full. */
    function add(name, instance, sub) {
      const o = observerFor(name, instance);
      if (o.subs.size >= MAX_REGISTRATIONS) return null;
      const id = ++nextId;
      const entry = { ...sub, id };
      o.subs.set(id, entry);
      let same = o.byEvent.get(entry.event);
      if (!same) {
        same = new Map();
        o.byEvent.set(entry.event, same);
      }
      same.set(id, entry);
      return id;
    }

    /** Remove a registration. Idempotent. */
    function remove(name, id) {
      const o = observers.get(name);
      return Boolean(o && unlink(o, id));
    }

    /** A resource stopped: drop its registrations and pending notices. */
    function drop(name) {
      observers.delete(name);
    }

    /** Retire watches bound to one actor generation. */
    function retire(sessionId, generation) {
      for (const o of observers.values()) {
        for (const [id, sub] of [...o.subs]) {
          if (sub.generation !== null && sub.session === sessionId && sub.generation === generation) unlink(o, id);
        }
      }
    }

    return Object.freeze({ emit, after, add, remove, drop, retire });
  }

  const api = Object.freeze({ NAMES, MAX_REGISTRATIONS, MAX_QUEUED, create });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXEvents = api;
})(globalThis);
