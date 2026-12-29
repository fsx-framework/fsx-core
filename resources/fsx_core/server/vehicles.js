// SPDX-License-Identifier: GPL-3.0-only
'use strict';
/*
 * Vehicle entities in FXServer: wires the spawner of server/entities.js to
 * the game's natives, the core calls of server/adapter.js and the exports.
 * Loads after server/adapter.js.
 *
 * Every export checks the calling resource first: registered, configured
 * and holding vehicle.read (no invoking resource reads or acts). Spawn
 * and despawn read the vehicle as the caller and mark or store it as the
 * caller (vehicle.store), so the core decides every durable change. The
 * entity side needs OneSync: CreateVehicleServerSetter, entityRemoved and
 * entity state bags. A native this server build lacks turns its part
 * off.
 *
 * The links are written to a file when fsx_core stops and taken over when
 * it starts, before any script can ask.
 */
(() => {
const A = globalThis.FSXAdapter;
const E = globalThis.FSXEntities;
const SELF = GetCurrentResourceName();
const FILE = '.vehicle-links.json';
const native = (name) => (typeof globalThis[name] === 'function' ? globalThis[name] : null);
const call = (name, ...args) => {
  const fn = native(name);
  return fn ? fn(...args) : undefined;
};

/** The entity's replicated state bag, or null without one. */
function bag(entity) {
  const make = native('Entity');
  const handle = make ? make(entity) : null;
  return handle && handle.state && typeof handle.state.set === 'function' ? handle.state : null;
}

/**
 * A coordinate for a native. FiveM hands a whole number over as an integer,
 * which a native that expects a float reads bit for bit (-611 is NaN there),
 * so a whole number goes a tenth of a millimetre up.
 */
const decimal = (n) => (Number.isInteger(n) ? n + 0.0001 : n);

const natives = {
  create(model, type, x, y, z, heading) {
    const hash = typeof model === 'string' ? call('GetHashKey', model) : model;
    return Number(call('CreateVehicleServerSetter', hash, type, decimal(x), decimal(y), decimal(z), decimal(heading))) || 0;
  },
  exists: (e) => Boolean(call('DoesEntityExist', e)),
  netId: (e) => Number(call('NetworkGetNetworkIdFromEntity', e)) || null,
  remove: (e) => call('DeleteEntity', e),
  plate: (e, text) => { if (typeof text === 'string') call('SetVehicleNumberPlateText', e, text); },
  owner: (e) => {
    const o = Number(call('NetworkGetEntityOwner', e));
    return Number.isInteger(o) ? o : -1;
  },
  bucket: (e, n) => call('SetEntityRoutingBucket', e, n),
  // Kept when its owner leaves (orphan mode 2, "keep").
  persist: (e) => call('SetEntityOrphanMode', e, 2),
  state: (e, key, value) => {
    const s = bag(e);
    if (s) s.set(key, value, true);
  },
  stateOf: (e, key) => {
    const s = bag(e);
    return s ? s[key] : undefined;
  },
  all: () => {
    const list = call('GetAllVehicles');
    return Array.isArray(list) ? list : [];
  },
  position: (e) => {
    const c = call('GetEntityCoords', e);
    const p = E.point(c);
    return p ? { ...p, heading: Number(call('GetEntityHeading', e)) || 0 } : null;
  },
  driver: (e) => Number(call('GetPedInVehicleSeat', e, -1)) || 0,
  warp: (src, e) => {
    const ped = call('GetPlayerPed', String(src));
    if (!ped || Number(call('GetEntityHealth', ped)) <= 0) return false;
    call('TaskWarpPedIntoVehicle', ped, e, -1);
    return true;
  },
};

const spawner = E.createSpawner({
  natives,
  get: (who, vehicleId, cb) => A.callResource(who, 'vehicle.get', { vehicleId }, cb, globalThis.FSXGameplay.oneVehicle),
  setStored: (who, actor, input, operationId, cb) => A.callAs(who, 'vehicle.setStored', actor, {
    vehicleId: input.vehicleId, stored: input.stored, expectedVersion: String(input.expectedVersion),
  }, operationId, cb, undefined, { ordered: true }),
  sourceOf: (actor) => {
    const at = A.current(actor);
    return at ? at.src : null;
  },
  alive: (who) => A.alive(who),
  running: (name) => A.running(name),
  emit: (event, payload) => A.granted(event, Object.freeze(payload), 'vehicle.read'),
  timers: { setTimeout, clearTimeout },
  now: () => Date.now(),
  mark: A.mark,
});

/** Link the vehicles a restart of fsx_core left on the road. */
function takeOver() {
  const text = LoadResourceFile(SELF, FILE);
  let list = [];
  try {
    list = text ? JSON.parse(text) : [];
  } catch {
    A.mark('vehicles.links_unreadable', {});
  }
  const r = spawner.takeOver(list);
  if (r.linked + r.cleared > 0) A.mark('vehicles.taken_over', r);
}

takeOver();
if (typeof on === 'function') {
  on('entityRemoved', (entity) => spawner.removed(Number(entity)));
  on('onResourceStop', (name) => {
    if (name === SELF) SaveResourceFile(SELF, FILE, JSON.stringify(spawner.links()), -1);
  });
}
const watchBags = native('AddStateBagChangeHandler');
if (watchBags) {
  watchBags(E.BAG_ID, null, (bagName, _key, value) => {
    const entity = Number(call('GetEntityFromStateBagName', bagName)) || 0;
    if (entity !== 0) spawner.bagChanged(entity, value);
  });
}
const tracker = setInterval(() => spawner.track(), E.TRACK_MS);
if (tracker && typeof tracker.unref === 'function') tracker.unref();

/** The calling resource as `{ who }`, registered and holding vehicle.read, or `{ error }`. */
function caller() {
  const who = A.consumer();
  if (who.error) return { error: who.error };
  if (who.entry.denied) return { error: A.err('FORBIDDEN', 'this resource is not configured for the core', 'never') };
  if (!who.entry.registered) return { error: A.err('NOT_READY', 'resource is not registered yet', 'refresh') };
  if (!who.entry.grants.includes('vehicle.read')) return { error: A.err('FORBIDDEN', 'this resource may not read vehicles', 'never') };
  return { who };
}

const api = {
  /** Async: spawn a registered vehicle. */
  fsxVehiclesSpawn(vehicleId, coords, heading, options, cb) {
    const c = caller();
    if (c.error) return c.error;
    if (typeof cb !== 'function') return A.err('INVALID_ARGUMENT', 'a callback is required', 'fix');
    if (!A.active()) return A.err('UNAVAILABLE', 'core link is not active', 'backoff');
    return spawner.spawn(c.who, vehicleId, coords, heading, options, cb);
  },
  /** Async: despawn a spawned registered vehicle, storing it first when asked. */
  fsxVehiclesDespawn(ref, options, cb) {
    const c = caller();
    if (c.error) return c.error;
    if (typeof cb !== 'function') return A.err('INVALID_ARGUMENT', 'a callback is required', 'fix');
    const storing = options && typeof options === 'object' && options.store !== undefined && options.store !== null && options.store !== false;
    if (storing && !A.active()) return A.err('UNAVAILABLE', 'core link is not active', 'backoff');
    return spawner.despawn(c.who, ref, options, cb);
  },
  /** Local: the vehicleId linked to an entity or net ID, as `[id or null, null]`, or `[null, err]`. */
  fsxVehiclesFromEntity(ref) {
    const c = caller();
    if (c.error) return [null, c.error];
    return [spawner.fromEntity(ref), null];
  },
  /** Local: `[{ entity, netId } or null, null]` for a vehicleId, or `[null, err]`. */
  fsxVehiclesEntityOf(vehicleId) {
    const c = caller();
    if (c.error) return [null, c.error];
    if (typeof vehicleId !== 'string' || !E.ID.test(vehicleId)) return [null, A.err('INVALID_ARGUMENT', 'vehicleId must be a vehicle ID', 'fix')];
    return [spawner.entityOf(vehicleId), null];
  },
};

for (const [name, fn] of Object.entries(api)) exports(name, fn);
globalThis.FSXVehicles = Object.freeze({ spawner });
if (typeof module === 'object' && module && module.exports) module.exports = api;
})();
