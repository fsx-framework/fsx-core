// SPDX-License-Identifier: GPL-3.0-only
'use strict';
/*
 * Vehicle entities: the link between a spawned entity and its registered
 * vehicle, and spawn, despawn and respawn. Pure: natives, core calls and
 * notices come in as dependencies, so the logic is tested without FXServer.
 * server/vehicles.js wires it to the game and the exports.
 *
 * The index maps a vehicleId to one link and the link's entity and net ID
 * back to it, as server/ids.js maps characters: each lookup is one Map
 * read. The replicated entity state `fsx:vehicleId` mirrors the index for
 * clients and other scripts; it belongs to fsx_core, and any other write
 * to it is put back (`bagChanged`).
 *
 * Spawn reads the vehicle as the calling resource (vehicle.get, so
 * vehicle.read), creates the entity with the plate, links it, then, given
 * an actor, marks it `out` with vehicle.setStored (vehicle.store; the core
 * checks the owner or a key holder). A failed or declined mark deletes the
 * entity again, so a marked vehicle never lacks an entity it was spawned
 * with. Its stored props reach the entity's owner through the replicated
 * state `fsx:props`, set once the entity has an owner (client/lib.lua
 * applies them). Despawn optionally stores it first (vehicle.setStored to
 * a place, by default where it was before the spawn) and deletes the
 * entity only after the store committed. A persistent vehicle whose
 * entity is removed by anything else is spawned again where it was last
 * seen, if the core still has it where the spawn left it; at most
 * RESPAWN_LIMIT times a minute.
 *
 * The entities outlive a restart of fsx_core. `links` lists the index for
 * the next start, and `takeOver` links again what is still there.
 */
(function (root) {
  const ID = /^[A-Za-z0-9._:-]{1,64}$/;
  const STORED = /^(garage:[a-z0-9_-]{1,32}|impound)$/;
  const TYPES = new Set(['automobile', 'bike', 'boat', 'heli', 'plane', 'submarine', 'trailer', 'train']);
  const BAG_ID = 'fsx:vehicleId';
  const BAG_PROPS = 'fsx:props';
  /** How long spawn waits for an owner before sending the props anyway. */
  const OWNER_WAIT_MS = 5000;
  const OWNER_POLL_MS = 100;
  /** How long spawn asks for the driver's seat, and how often. */
  const SEAT_WAIT_MS = 10000;
  const SEAT_POLL_MS = 250;
  const TRACK_MS = 5000;
  const RESPAWN_LIMIT = 3;
  const RESPAWN_WINDOW_MS = 60000;
  /** A respawn's read of the vehicle that does not answer in time is dropped. */
  const READ_WAIT_MS = 5000;
  const MAX_COORD = 100000;

  const err = (code, message, retry) => ({ code, message, retry });
  const invalid = (message) => err('INVALID_ARGUMENT', message, 'fix');
  const finite = (n) => typeof n === 'number' && Number.isFinite(n) && Math.abs(n) <= MAX_COORD;

  /** Options as an object; an empty Lua table arrives as `[]`. Null when they are not a table. */
  function table(options) {
    if (options === undefined || options === null) return {};
    if (Array.isArray(options)) return options.length === 0 ? {} : null;
    return typeof options === 'object' ? options : null;
  }

  /** `{ x, y, z }` from an object or `[x, y, z]`, or null. */
  function point(c) {
    if (Array.isArray(c)) c = { x: c[0], y: c[1], z: c[2] };
    if (c === null || typeof c !== 'object') return null;
    const p = { x: Number(c.x), y: Number(c.y), z: Number(c.z) };
    return finite(p.x) && finite(p.y) && finite(p.z) ? p : null;
  }

  // ------------------------------------------------------------- index

  function createIndex() {
    const byVehicle = new Map();
    const byEntity = new Map();
    const byNet = new Map();

    /** Add a link; a previous link of the same vehicle is dropped first. */
    function add(link) {
      const old = byVehicle.get(link.vehicleId);
      if (old) drop(old);
      byVehicle.set(link.vehicleId, link);
      byEntity.set(link.entity, link);
      if (link.netId) byNet.set(link.netId, link);
    }

    /** Remove a link. Idempotent; never removes a newer link of the vehicle. */
    function drop(link) {
      if (byVehicle.get(link.vehicleId) === link) byVehicle.delete(link.vehicleId);
      if (byEntity.get(link.entity) === link) byEntity.delete(link.entity);
      if (link.netId && byNet.get(link.netId) === link) byNet.delete(link.netId);
    }

    /**
     * The link `ref` names: an entity handle first, else a net ID; or
     * `{ entity }` or `{ netId }` to say which. Null when none.
     */
    function resolve(ref) {
      if (Number.isInteger(ref)) return byEntity.get(ref) || byNet.get(ref) || null;
      if (ref && typeof ref === 'object') {
        if (Number.isInteger(ref.entity)) return byEntity.get(ref.entity) || null;
        if (Number.isInteger(ref.netId)) return byNet.get(ref.netId) || null;
      }
      return null;
    }

    /** Slow check that the three maps agree; null or the first difference. */
    function verify() {
      for (const [id, l] of byVehicle) {
        if (l.vehicleId !== id) return `vehicle ${id} holds another link`;
        if (byEntity.get(l.entity) !== l) return `entity ${l.entity} differs`;
        if (l.netId && byNet.get(l.netId) !== l) return `net ID ${l.netId} differs`;
      }
      for (const l of byEntity.values()) if (byVehicle.get(l.vehicleId) !== l) return `entity ${l.entity} is stale`;
      for (const l of byNet.values()) if (byVehicle.get(l.vehicleId) !== l) return `net ID ${l.netId} is stale`;
      return null;
    }

    return Object.freeze({
      add,
      drop,
      resolve,
      verify,
      vehicle: (vehicleId) => byVehicle.get(vehicleId) || null,
      entity: (entity) => byEntity.get(entity) || null,
      all: () => [...byVehicle.values()],
      size: () => byVehicle.size,
    });
  }

  // ------------------------------------------------------------- spawner

  /**
   * deps:
   * - `natives`: `create(model, type, x, y, z, heading)` -> entity or 0,
   *   `exists(e)`, `netId(e)`, `remove(e)`, `plate(e, text)`, `owner(e)`
   *   (the owning player's source, or -1), `bucket(e, n)`, `persist(e)`,
   *   `state(e, key, value)` (replicated), `position(e)` -> `{ x, y, z,
   *   heading }` or null, `driver(e)` (the ped in the driver's seat, or 0),
   *   `warp(source, e)` (false without a living ped), `stateOf(e, key)`,
   *   `all()` (every vehicle entity);
   * - `get(who, vehicleId, cb)`: vehicle.get as that resource;
   * - `setStored(who, actor, input, operationId, cb)`: vehicle.setStored;
   * - `sourceOf(actor)`: the player of a current handle, or null;
   * - `alive(who)`: whether that resource instance still runs;
   * - `running(name)`: the running, registered instance of that resource,
   *   or null;
   * - `emit(event, payload)`: a notice for resources holding vehicle.read;
   * - `timers` { setTimeout, clearTimeout, setInterval?, clearInterval? },
   *   `now()`, `mark(event, fields)`.
   */
  function createSpawner(d) {
    const index = createIndex();
    // vehicleId -> true while a spawn or despawn of it is under way
    const busy = new Set();
    let token = 0;
    let reverted = 0;

    function linkOf(vehicleId, entity, fields) {
      return { vehicleId, entity, netId: d.natives.netId(entity) || null, ...fields };
    }

    function publicLink(link) {
      return { vehicleId: link.vehicleId, entity: link.entity, netId: link.netId };
    }

    /** Send the props once the entity has an owner, or after OWNER_WAIT_MS. */
    function sendProps(link) {
      // The plate is set on the server; an empty props object sends nothing.
      const stored = link.props && typeof link.props === 'object' && !Array.isArray(link.props) ? link.props : null;
      if (!stored || Object.keys(stored).length === 0) return;
      const props = { ...stored, plate: link.plate };
      const t = ++token;
      const started = d.now();
      const attempt = () => {
        if (index.vehicle(link.vehicleId) !== link || !d.natives.exists(link.entity)) return;
        if (d.natives.owner(link.entity) > 0 || d.now() - started >= OWNER_WAIT_MS) {
          d.natives.state(link.entity, BAG_PROPS, { t, p: props });
          return;
        }
        d.timers.setTimeout(attempt, OWNER_POLL_MS);
      };
      attempt();
    }

    /**
     * Seat player `src` as the driver. The player's game drops the task
     * while it does not have the vehicle yet, so ask until someone sits
     * there, the player or the vehicle is gone, or the time is up.
     */
    function seat(src, link) {
      const started = d.now();
      const attempt = () => {
        if (index.vehicle(link.vehicleId) !== link || !d.natives.exists(link.entity)) return;
        if (d.natives.driver(link.entity) !== 0 || !d.natives.warp(src, link.entity)) return;
        if (d.now() - started < SEAT_WAIT_MS) d.timers.setTimeout(attempt, SEAT_POLL_MS);
      };
      attempt();
    }

    /**
     * Create and link the entity for vehicle `v`: `{ link }` or `{ error }`.
     * `place` is `{ x, y, z, heading, type, bucket, persistent }`.
     */
    function materialize(who, v, place) {
      const entity = d.natives.create(v.model, place.type, place.x, place.y, place.z, place.heading);
      if (!Number.isInteger(entity) || entity === 0 || !d.natives.exists(entity)) {
        return { error: err('UNAVAILABLE', 'the vehicle entity was not created', 'backoff') };
      }
      d.natives.plate(entity, v.plate);
      if (place.bucket !== null) d.natives.bucket(entity, place.bucket);
      if (place.persistent) d.natives.persist(entity);
      const link = linkOf(v.vehicleId, entity, {
        who, plate: v.plate, model: v.model, props: v.props, stored: v.stored, previous: v.stored, place: { ...place }, respawns: [],
      });
      index.add(link);
      d.natives.state(entity, BAG_ID, v.vehicleId);
      return { link };
    }

    /** Unlink and delete; `reason` goes to the despawned notice. */
    function destroy(link, reason, extra = {}) {
      index.drop(link);
      if (d.natives.exists(link.entity)) d.natives.remove(link.entity);
      d.emit('vehicle.despawned', { ...publicLink(link), reason, ...extra });
    }

    /** Clean spawn input: `{ input }` or `{ error }`. */
    function spawnInput(vehicleId, coords, heading, options) {
      if (typeof vehicleId !== 'string' || !ID.test(vehicleId)) return { error: invalid('vehicleId must be a vehicle ID') };
      const at = point(coords);
      if (!at) return { error: invalid('coords must be { x, y, z } in metres') };
      const h = heading === undefined || heading === null ? 0 : Number(heading);
      if (!Number.isFinite(h)) return { error: invalid('heading must be a number') };
      const o = table(options);
      if (!o) return { error: invalid('options must be a table') };
      const type = o.type === undefined || o.type === null ? 'automobile' : o.type;
      if (!TYPES.has(type)) return { error: invalid(`type must be one of ${[...TYPES].join(', ')}`) };
      const bucket = o.bucket === undefined || o.bucket === null ? null : o.bucket;
      if (bucket !== null && (!Number.isInteger(bucket) || bucket < 0 || bucket > 2147483647)) return { error: invalid('bucket must be a routing bucket') };
      const actor = o.actor === undefined || o.actor === null ? null : o.actor;
      const markOut = actor !== null && o.markOut !== false;
      if (markOut && (typeof o.operationId !== 'string' || o.operationId === '')) return { error: invalid('marking it out needs an operationId') };
      return {
        input: {
          vehicleId, actor, markOut, operationId: markOut ? o.operationId : null, warp: o.warp === true && actor !== null,
          place: { ...at, heading: ((h % 360) + 360) % 360, type, bucket, persistent: o.persistent === true },
        },
      };
    }

    /**
     * Spawn a registered vehicle for `who`. `cb(value, error)` once, with
     * `{ spawned = true, vehicleId, entity, netId, plate, stored, receipt? }`,
     * or `{ spawned = false, receipt }` when the core declined the mark.
     * Returns a local refusal or null.
     */
    function spawn(who, vehicleId, coords, heading, options, cb) {
      const c = spawnInput(vehicleId, coords, heading, options);
      if (c.error) return c.error;
      const input = c.input;
      const held = index.vehicle(vehicleId);
      if (held) {
        if (d.natives.exists(held.entity)) {
          const e = err('INVALID_ARGUMENT', 'that vehicle is already spawned', 'refresh');
          e.netId = held.netId;
          return e;
        }
        destroy(held, 'removed');
      }
      if (busy.has(vehicleId)) return err('NOT_READY', 'that vehicle is being spawned or despawned', 'refresh');
      busy.add(vehicleId);
      const done = (value, error) => {
        busy.delete(vehicleId);
        cb(value, error);
      };
      const refused = d.get(who, vehicleId, (v, e) => {
        if (e) return done(null, e);
        const made = materialize(who, v, input.place);
        if (made.error) return done(null, made.error);
        const { link } = made;
        const finish = (receipt) => {
          if (input.warp) {
            const src = d.sourceOf(input.actor);
            if (src !== null) seat(src, link);
          }
          sendProps(link);
          d.emit('vehicle.spawned', { ...publicLink(link), resource: who.name, respawned: false });
          const value = { spawned: true, ...publicLink(link), plate: link.plate, stored: link.stored };
          if (receipt) value.receipt = receipt;
          done(value, null);
        };
        if (!input.markOut || v.stored === 'out') return finish(null);
        const stale = d.setStored(who, input.actor, { vehicleId, stored: 'out', expectedVersion: v.version }, input.operationId, (r, e2) => {
          if (e2 || !r || r.status !== 'committed') {
            // Not marked (or unknown): the vehicle keeps no entity from this spawn.
            index.drop(link);
            if (d.natives.exists(link.entity)) d.natives.remove(link.entity);
            return e2 ? done(null, e2) : done({ spawned: false, receipt: r }, null);
          }
          link.stored = 'out';
          finish(r);
        });
        if (stale) {
          index.drop(link);
          d.natives.remove(link.entity);
          done(null, stale);
        }
      });
      if (refused) busy.delete(vehicleId);
      return refused || null;
    }

    /**
     * Despawn the vehicle `ref` names. With `options.store` (a place, or
     * true for where it was before the spawn), `actor` and `operationId`,
     * store it first and delete only after the store committed. `cb` gets
     * `{ despawned, vehicleId, stored?, receipt? }`. Returns a refusal or null.
     */
    function despawn(who, ref, options, cb) {
      const link = index.resolve(ref);
      if (!link) return err('INVALID_ARGUMENT', 'that is not a spawned registered vehicle', 'refresh');
      const o = table(options);
      if (!o) return invalid('options must be a table');
      if (busy.has(link.vehicleId)) return err('NOT_READY', 'that vehicle is being spawned or despawned', 'refresh');
      if (o.store === undefined || o.store === null || o.store === false) {
        destroy(link, 'despawned');
        cb({ despawned: true, vehicleId: link.vehicleId }, null);
        return null;
      }
      const stored = o.store === true ? link.previous : o.store;
      if (typeof stored !== 'string' || !STORED.test(stored)) return invalid('store must be garage:<id>, impound, or true for where it was');
      if (o.actor === undefined || o.actor === null) return invalid('storing needs an actor');
      if (typeof o.operationId !== 'string' || o.operationId === '') return invalid('storing needs an operationId');
      busy.add(link.vehicleId);
      const done = (value, error) => {
        busy.delete(link.vehicleId);
        cb(value, error);
      };
      const refused = d.get(who, link.vehicleId, (v, e) => {
        if (e) return done(null, e);
        const stale = d.setStored(who, o.actor, { vehicleId: link.vehicleId, stored, expectedVersion: v.version }, o.operationId, (r, e2) => {
          if (e2) return done(null, e2);
          if (!r || r.status !== 'committed') return done({ despawned: false, vehicleId: link.vehicleId, receipt: r }, null);
          if (index.vehicle(link.vehicleId) === link) destroy(link, 'despawned', { stored });
          done({ despawned: true, vehicleId: link.vehicleId, stored, receipt: r }, null);
        });
        if (stale) done(null, stale);
      });
      if (refused) busy.delete(link.vehicleId);
      return refused || null;
    }

    /** Spawn a persistent vehicle again after its entity was removed. */
    function respawn(link) {
      const now = d.now();
      const recent = link.respawns.filter((t) => now - t < RESPAWN_WINDOW_MS);
      if (recent.length >= RESPAWN_LIMIT) {
        d.mark('vehicles.respawn_stopped', { vehicleId: link.vehicleId, limit: RESPAWN_LIMIT });
        return;
      }
      // A link taken over from before a restart knows its resource by name.
      const who = link.who || d.running(link.resource);
      if (!who || !d.alive(who)) {
        d.mark('vehicles.respawn_skipped', { vehicleId: link.vehicleId, reason: 'resource stopped' });
        return;
      }
      let answered = false;
      const guard = d.timers.setTimeout(() => {
        if (answered) return;
        answered = true;
        d.mark('vehicles.respawn_skipped', { vehicleId: link.vehicleId, reason: 'no answer' });
      }, READ_WAIT_MS);
      const refused = d.get(who, link.vehicleId, (v, e) => {
        if (answered) return;
        answered = true;
        d.timers.clearTimeout(guard);
        // Only while the core still has it where the spawn left it.
        if (e || !v || v.stored !== link.stored || index.vehicle(link.vehicleId) || busy.has(link.vehicleId)) {
          d.mark('vehicles.respawn_skipped', { vehicleId: link.vehicleId, reason: e ? e.code : 'moved' });
          return;
        }
        const made = materialize(who, v, link.place);
        if (made.error) {
          d.mark('vehicles.respawn_failed', { vehicleId: link.vehicleId });
          return;
        }
        made.link.stored = link.stored;
        made.link.previous = link.previous;
        made.link.respawns = [...recent, now];
        sendProps(made.link);
        d.emit('vehicle.spawned', { ...publicLink(made.link), resource: who.name, respawned: true });
      });
      if (refused) {
        answered = true;
        d.timers.clearTimeout(guard);
        d.mark('vehicles.respawn_skipped', { vehicleId: link.vehicleId, reason: refused.code });
      }
    }

    /** FXServer removed an entity (entityRemoved). */
    function removed(entity) {
      const link = index.entity(entity);
      if (!link) return;
      const at = d.natives.position(entity);
      if (at) link.place = { ...link.place, x: at.x, y: at.y, z: at.z, heading: at.heading };
      index.drop(link);
      d.emit('vehicle.despawned', { ...publicLink(link), reason: 'removed' });
      if (link.place.persistent) respawn(link);
    }

    /**
     * The `fsx:vehicleId` state of `entity` became `value`: anything but the
     * index's answer is put back on the next turn.
     */
    function bagChanged(entity, value) {
      const link = index.entity(entity);
      const want = link ? link.vehicleId : null;
      if ((value === undefined ? null : value) === want) return false;
      reverted++;
      if (reverted === 1 || reverted % 100 === 0) d.mark('vehicles.bag_reverted', { count: reverted });
      d.timers.setTimeout(() => {
        if (d.natives.exists(entity)) d.natives.state(entity, BAG_ID, index.entity(entity) ? index.entity(entity).vehicleId : null);
      }, 0);
      return true;
    }

    /** Every link as plain data, for `takeOver` after a restart of fsx_core. */
    function links() {
      return index.all().map((l) => ({
        vehicleId: l.vehicleId, entity: l.entity, netId: l.netId, resource: l.who ? l.who.name : l.resource,
        plate: l.plate, model: l.model, stored: l.stored, previous: l.previous, place: l.place,
      }));
    }

    /** Whether `l` has the shape `links` writes. */
    function sound(l) {
      return Boolean(l) && typeof l === 'object' && typeof l.vehicleId === 'string' && ID.test(l.vehicleId)
        && Number.isInteger(l.entity) && typeof l.resource === 'string'
        && l.place !== null && typeof l.place === 'object' && point(l.place) !== null;
    }

    /**
     * Link again what `links` listed before a restart: each entity that
     * still exists under its net ID and carries its vehicle's ID. One that
     * went away meanwhile is not spawned again, since the script that
     * spawned it may have tidied up. An ID on any other vehicle was written
     * while nobody guarded it and is taken off. Returns the counts.
     */
    function takeOver(list) {
      const result = { linked: 0, gone: 0, cleared: 0 };
      for (const l of Array.isArray(list) ? list.filter(sound) : []) {
        const there = d.natives.exists(l.entity) && (d.natives.netId(l.entity) || null) === l.netId
          && d.natives.stateOf(l.entity, BAG_ID) === l.vehicleId;
        if (!there || index.vehicle(l.vehicleId) || index.entity(l.entity)) {
          result.gone++;
          continue;
        }
        index.add({ ...l, who: null, place: { ...l.place }, respawns: [] });
        result.linked++;
      }
      for (const entity of d.natives.all()) {
        const id = d.natives.stateOf(entity, BAG_ID);
        if (id === undefined || id === null || index.entity(entity)) continue;
        d.natives.state(entity, BAG_ID, null);
        result.cleared++;
      }
      return result;
    }

    /** Remember where persistent vehicles are, for a respawn. */
    function track() {
      for (const link of index.all()) {
        if (!link.place.persistent) continue;
        if (!d.natives.exists(link.entity)) {
          removed(link.entity);
          continue;
        }
        const at = d.natives.position(link.entity);
        if (at) link.place = { ...link.place, x: at.x, y: at.y, z: at.z, heading: at.heading };
      }
    }

    return Object.freeze({
      spawn,
      despawn,
      removed,
      bagChanged,
      track,
      links,
      takeOver,
      index,
      /** The vehicleId linked to `ref`, or null. */
      fromEntity: (ref) => {
        const link = index.resolve(ref);
        return link ? link.vehicleId : null;
      },
      /** `{ entity, netId }` of a spawned vehicle, or null. */
      entityOf: (vehicleId) => {
        const link = index.vehicle(vehicleId);
        return link ? { entity: link.entity, netId: link.netId } : null;
      },
      reverted: () => reverted,
    });
  }

  const api = Object.freeze({
    createIndex, createSpawner, point, BAG_ID, BAG_PROPS, TRACK_MS, RESPAWN_LIMIT, RESPAWN_WINDOW_MS, OWNER_WAIT_MS, SEAT_WAIT_MS, ID,
  });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXEntities = api;
})(globalThis);
