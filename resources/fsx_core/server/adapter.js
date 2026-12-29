// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * The fsx_core adapter. Loads after server/link.js, server/events.js,
 * server/consumers.js and server/view.js.
 *
 * - Credential: the server-only ConVar `fsx_link`, restricted to this
 *   resource by `add_convar_permission` in the provisioned cfg. Read once and
 *   overwritten with `removed` (txAdmin pattern): FXServer prints any ConVar
 *   on a console query by name. Restarting fsx_core needs the cfg executed
 *   again.
 * - Players: capture the temporary source, a fresh connection nonce and the
 *   single license identifier at playerConnecting; bind the final source at
 *   playerJoining after checking the same license; close by nonce at
 *   playerDropped, even while a bind or selection is in flight. Binds go
 *   through a paced queue and are retried while the record is current.
 * - Fences: a close or retire is retried until the core acknowledges it; if
 *   that fails, the link is reset, which closes every binding made over it.
 *   A select or logout that fails is fenced the same way for that player:
 *   close, then bind again under a fresh nonce.
 * - Consumers: the calling resource is GetInvokingResource() at the export,
 *   never an argument. Each resource start is a fresh instance, registered
 *   with the core and retired on stop; its callbacks are dropped after.
 *   A resource the core refuses to register hears no events. Registration,
 *   and calls that wait for it, live in server/consumers.js.
 * - Views: each ready player has one projected view and revision. Change
 *   batches, repair and the `requires` gate live in server/view.js; field
 *   reads and event payloads are filtered by the consumer's read grants.
 *   Ready group counts live in server/roster.js, fed by the same views.
 * - Containers: each changed stash, drop or vehicle part of a
 *   `containers` frame is an `inventory.container` notice for registered
 *   resources holding inventory.read, a stash only for resources that may
 *   open it. A container call's
 *   callback runs after the notices queued before its result. The
 *   resource-level reads inventory.drops, inventory.catalog and vehicle.get
 *   carry no session.
 * - Vehicles: each entry of a `vehicles` frame is a `vehicle.changed`
 *   notice for registered resources holding vehicle.read; a vehicle call's callback runs after the notices queued before it.
 * - Money: each event of a `money` frame is a `money.payroll`,
 *   `invoice.changed` or `money.changed` notice for registered resources
 *   holding money.read; a `money.changed` registration
 *   may be narrowed to one actor's character. A call that moves money or
 *   changes an invoice has its callback run after the notices queued
 *   before its result, as a container call's does.
 * - Identity: each event of an `identity` frame is a
 *   `license.changed` notice for resources holding licenses.read, or a
 *   `character.created` / `character.deleted` notice for resources holding
 *   character.select or character.events.
 * - Tokens: a connecting player's hardware tokens go to the
 *   gate and to the bind as SHA-256 digests (at most 16); a raw token is
 *   never logged, kept or sent. The bind answers the account's redacted
 *   reference (`accountRef`) and its character slots.
 * - Extensions observe the player
 *   lifecycle and audit summaries through `observe`; see `notify`.
 * - Every callback runs from the link's scheduler on the game thread.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope (left unindented).
 */
(() => {
const Link = globalThis.FSXLink;
const SELF = GetCurrentResourceName();
const crypto = require('node:crypto');
const CONVAR = 'fsx_link';
const REMOVED = 'removed';
const SDK_VERSION = '1.1.1';
const MARK = '[fsx] ';
/** Binds in flight at once; the core reserves 64 lifecycle slots per link. */
const BIND_WINDOW = 32;
const RETRY_MIN_MS = 250;
const RETRY_MAX_MS = 5000;
/** A close or retire is retried this many times before the link is reset. */
const FENCE_ATTEMPTS = 5;
const BIND_ATTEMPTS = 8;
/** Connecting entries older than this never joined and are forgotten. */
const CONNECTING_TTL_MS = 5 * 60 * 1000;
/** A call waits this long for its resource's registration: two attempts. */
const REGISTER_WAIT_MS = 5000;
const TRANSIENT = new Set(['OVERLOADED', 'UNAVAILABLE', 'DEADLINE_EXCEEDED']);
/** Token digests one connection presents. */
const MAX_TOKENS = 16;
/** Tokens read from FXServer per player, at most. */
const MAX_TOKEN_READS = 64;

function mark(event, fields) {
  console.log(MARK + JSON.stringify({ event, ...fields }));
}

function err(code, message, retry) {
  return { code, message, retry };
}

// ------------------------------------------------------------- observers

/**
 * Extensions observe the player lifecycle: `connecting` (the temporary source
 * and `{ name, license, deferrals }`), `bound`, `loaded`, `changed` (with the
 * revision and field names), `resynced` and `closed` (with the reason), each
 * with the final source and the player record; `linked` with the welcome's
 * `adapter` settings when a link becomes active, before players bind again;
 * and `audit` with a committed operation's summary; and `answered` (method,
 * source, record, input, value) after each successful call for a ready view,
 * before its callback. They run in the same scheduler turn, after the
 * adapter's own state is updated. An observer that throws is logged and
 * cannot stop the others. `accepts` lists the optional additions an observer
 * needs from the core.
 */
const observers = [];

function notify(hook, ...args) {
  for (const o of observers) {
    if (typeof o[hook] !== 'function') continue;
    try {
      o[hook](...args);
    } catch {
      mark('observer.failed', { hook });
    }
  }
}

/**
 * What server/quick.js does for calls answered by the adapter. Without it
 * every call takes the normal way.
 */
let quick = { hold: () => false, flush: () => true, normal: () => () => {}, mint() {}, block: () => null, registered() {}, ended() {}, stopped() {}, stop() {} };

/**
 * The optional frames asked for at each hello: `money.changed` events,
 * which the adapter delivers itself, and what observers need.
 */
function accepted() {
  return [...new Set(['moneyChanges', ...observers.flatMap((o) => (Array.isArray(o.accepts) ? o.accepts : []))])];
}

function backoff(attempt) {
  const base = Math.min(RETRY_MAX_MS, RETRY_MIN_MS * 2 ** Math.min(attempt, 10));
  return Math.round(base / 2 + Math.random() * (base / 2));
}

// ------------------------------------------------------------- credential

function credential() {
  const raw = GetConvar(CONVAR, '');
  if (raw === REMOVED) {
    return { error: `ConVar ${CONVAR} was consumed by an earlier start; exec the credential cfg again before restarting fsx_core` };
  }
  if (!raw) return { error: `ConVar ${CONVAR} is empty or not readable by fsx_core` };
  // Overwrite before parsing: even a malformed value may hold key material.
  SetConvar(CONVAR, REMOVED);
  try {
    const b = JSON.parse(Buffer.from(raw, 'base64').toString('utf8'));
    for (const k of ['world', 'port', 'ca', 'cert', 'key']) if (!b[k]) return { error: `credential bundle lacks ${k}` };
    return { bundle: b };
  } catch {
    return { error: 'credential bundle is not base64 JSON' };
  }
}

// ------------------------------------------------------------- state

let link = null;
let linkActive = false;
let bundle = null;
// temporary source -> { nonce, license, at }
const connecting = new Map();
// final source -> player record (see newRecord)
const players = new Map();
// session ID -> final source
const bySession = new Map();
// final sources waiting to bind, in order
const bindQueue = [];
let bindsInFlight = 0;

function newRecord(license) {
  return Fresh.watch({
    nonce: crypto.randomBytes(16).toString('hex'),
    license,
    state: 'queued', // queued | binding | selecting | loading | ready
    sessionId: null,
    generation: null,
    // The account's redacted reference and slots, from the bind.
    accountRef: null,
    slots: null,
    ownSlots: false,
    view: null,
    rev: null, // BigInt revision of `view`
    repair: null, // the view's outstanding repair, see view.js
    pendingSelect: null,
    attempts: 0,
  });
}

function licenseOf(src) {
  const n = GetNumPlayerIdentifiers(src);
  let found = null;
  for (let i = 0; i < n; i++) {
    const id = GetPlayerIdentifier(src, i);
    if (typeof id === 'string' && id.startsWith('license:')) {
      if (found) return null; // ambiguous: refuse rather than guess
      found = id.slice('license:'.length);
    }
  }
  return found && /^[0-9a-fA-F]{40}$/.test(found) ? found.toLowerCase() : null;
}

/**
 * A player's hardware tokens as SHA-256 digests in lowercase hex:
 * deduplicated, at most 16, never the raw tokens. Empty when the host has no
 * token natives.
 */
function tokensOf(src) {
  if (typeof GetNumPlayerTokens !== 'function' || typeof GetPlayerToken !== 'function') return [];
  const out = [];
  const n = Math.min(Number(GetNumPlayerTokens(String(src))) || 0, MAX_TOKEN_READS);
  for (let i = 0; i < n && out.length < MAX_TOKENS; i++) {
    const token = GetPlayerToken(String(src), i);
    if (typeof token !== 'string' || token === '') continue;
    const digest = crypto.createHash('sha256').update(token, 'utf8').digest('hex');
    if (!out.includes(digest)) out.push(digest);
  }
  return out;
}

function finalSource(value) {
  const n = Number(value);
  return Number.isInteger(n) && n > 0 && n <= 2147483647 ? n : null;
}

// ------------------------------------------------------------- fences

/**
 * Send a close or retire until the core acknowledges it. A fence that cannot
 * be delivered resets the link, which closes everything made over it.
 */
function fence(kind, payload, attempt = 0) {
  if (!link || !linkActive) return; // the next link starts with empty registries
  const linkId = link.info() && link.info().linkId;
  const retry = (why) => {
    if (!link || !linkActive || (link.info() && link.info().linkId) !== linkId) return;
    if (attempt + 1 >= FENCE_ATTEMPTS) {
      mark('fence.failed', { kind, code: why });
      resetLink(`${kind} could not be delivered`);
      return;
    }
    setTimeout(() => fence(kind, payload, attempt + 1), backoff(attempt));
  };
  const refused = link.request(kind, payload, {}, (r) => {
    if (r.error && r.error.code !== 'STALE_SESSION') retry(r.error.code);
  });
  if (refused) retry(refused.code);
}

/**
 * The handles of this session, or of all, are no longer current. The SDK
 * makes operation IDs itself for the handles it knows.
 */
function ended(sessionId) {
  if (typeof TriggerEvent !== 'function') return;
  if (sessionId !== null) quick.ended(sessionId);
  if (sessionId) TriggerEvent('fsx_core:ended', sessionId);
  else if (sessionId === undefined) TriggerEvent('fsx_core:ended');
}

function closeRecord(record, reason) {
  View.closed(record);
  ended(record.sessionId);
  if (record.sessionId) bySession.delete(record.sessionId);
  record.state = 'closed';
  fence('close', { nonce: record.nonce, reason });
}

/** Close this player's binding and bind again under a fresh nonce. */
function rebind(src, record, why) {
  mark('fenced', { source: src, reason: why });
  emitClosed(src, record, 'fenced');
  closeRecord(record, 'fenced');
  const next = newRecord(record.license);
  players.set(src, next);
  enqueueBind(src);
}

// ------------------------------------------------------------- binding

function enqueueBind(src) {
  if (!bindQueue.includes(src)) bindQueue.push(src);
  pumpBinds();
}

function pumpBinds() {
  while (linkActive && bindsInFlight < BIND_WINDOW && bindQueue.length > 0) {
    const src = bindQueue.shift();
    const record = players.get(src);
    if (record && record.state === 'queued') sendBind(src, record);
  }
}

function sendBind(src, record) {
  record.state = 'binding';
  bindsInFlight++;
  let settled = false;
  const settle = () => {
    if (!settled) {
      settled = true;
      bindsInFlight--;
      setImmediate(pumpBinds);
    }
  };
  const payload = { source: src, nonce: record.nonce, provider: 'license', identifier: record.license };
  const tokens = tokensOf(src);
  if (tokens.length > 0) payload.tokens = tokens;
  const refused = link.request('bind', payload, {}, (r) => {
    settle();
    if (players.get(src) !== record) return; // dropped or replaced meanwhile
    if (!r.error) {
      record.state = 'selecting';
      record.sessionId = r.value.sessionId;
      record.generation = r.value.generation;
      record.accountRef = typeof r.value.accountRef === 'string' ? r.value.accountRef : null;
      record.slots = Number.isInteger(r.value.slots) ? r.value.slots : null;
      record.ownSlots = r.value.ownSlots === true;
      bySession.set(record.sessionId, src);
      mark('bind', { source: src, ok: true, generation: record.generation });
      notify('bound', src, record);
      return;
    }
    mark('bind', { source: src, ok: false, code: r.error.code });
    bindFailed(src, record, r.error.code);
  });
  if (refused) {
    settle();
    bindFailed(src, record, refused.code);
  }
}

function bindFailed(src, record, code) {
  if (code === 'OUTCOME_UNKNOWN') {
    // The core may hold a session for this nonce: fence it, then retry.
    rebind(src, record, 'bind outcome unknown');
    return;
  }
  record.attempts++;
  if (TRANSIENT.has(code) && record.attempts < BIND_ATTEMPTS) {
    record.state = 'queued';
    setTimeout(() => {
      if (players.get(src) === record && record.state === 'queued') enqueueBind(src);
    }, backoff(record.attempts));
    return;
  }
  players.delete(src);
  closeRecord(record, 'bind failed');
  DropPlayer(String(src), 'Could not start your session. Please reconnect.');
}

on('playerConnecting', (name, setKickReason, deferrals) => {
  const temp = finalSource(global.source);
  if (temp === null) return;
  const license = licenseOf(temp);
  if (!license) {
    setKickReason('This server requires a single license identifier.');
    CancelEvent();
    return;
  }
  connecting.set(temp, { license, at: Date.now() });
  notify('connecting', temp, { name, license, deferrals, tokens: tokensOf(temp) });
});

on('playerJoining', (oldId) => {
  const src = finalSource(global.source);
  if (src === null) return;
  const pending = connecting.get(finalSource(oldId));
  connecting.delete(finalSource(oldId));
  const license = licenseOf(src);
  if (!license || (pending && pending.license !== license)) {
    mark('bind', { source: src, ok: false, code: 'IDENTITY_CHANGED' });
    DropPlayer(String(src), 'Your identity changed while connecting. Please reconnect.');
    return;
  }
  // A missed drop leaves an old record: close it before replacing it.
  const old = players.get(src);
  if (old) closeRecord(old, 'replaced');
  players.set(src, newRecord(license));
  if (linkActive) enqueueBind(src);
});

on('playerDropped', () => {
  const src = finalSource(global.source);
  const record = players.get(src);
  if (!record) return;
  emitClosed(src, record, 'dropped');
  players.delete(src);
  closeRecord(record, 'dropped');
});

/** After a new link, bind every connected player again with fresh nonces. */
function rebindAll() {
  bySession.clear();
  Roster.clear(); // no view of the old link is ready
  Ids.clear();
  bindQueue.length = 0;
  const online = new Set();
  for (const s of getPlayers()) {
    const src = finalSource(s);
    if (src === null) continue;
    online.add(src);
    const license = licenseOf(src);
    if (!license) {
      players.delete(src);
      continue;
    }
    players.set(src, newRecord(license));
    bindQueue.push(src);
  }
  for (const src of players.keys()) if (!online.has(src)) players.delete(src);
  pumpBinds();
}

// Forget connections that never joined. The timer never keeps the process up.
const sweep = setInterval(() => {
  const cutoff = Date.now() - CONNECTING_TTL_MS;
  for (const [temp, c] of connecting) if (c.at < cutoff) connecting.delete(temp);
}, 60 * 1000);
if (sweep && typeof sweep.unref === 'function') sweep.unref();

// ------------------------------------------------------------- consumers

function caller() {
  const name = GetInvokingResource();
  return typeof name === 'string' && name.length > 0 && name !== SELF ? name : null;
}

/**
 * Whether a resource's fxmanifest.lua declares fsx_grants. A plural table is
 * stored as `fsx_grant` entries, a plain string under the key as written.
 */
function declaresGrants(name) {
  if (typeof GetNumResourceMetadata !== 'function' || typeof GetResourceMetadata !== 'function') return false;
  for (const key of ['fsx_grant', 'fsx_grants']) {
    const n = Number(GetNumResourceMetadata(name, key)) || 0;
    for (let i = 0; i < n; i++) {
      const value = GetResourceMetadata(name, key, i);
      if (typeof value === 'string' && value.length > 0) return true;
    }
  }
  return false;
}

/**
 * The group catalog, cached per link: read in pages from the core when the
 * first group reader registers on a link, and again on the next link (a core
 * restart is how its configuration reloads).
 */
const Catalog = FSXCatalog.create({ mark });

const consumers = FSXConsumers.create({
  request: (name, entry, cb) => link.request('register', { resource: name, instance: entry.instance, required: ['identity'], sdkVersion: SDK_VERSION }, {}, cb),
  active: () => linkActive,
  newInstance: () => crypto.randomBytes(16).toString('hex'),
  mark,
  timers: { setTimeout, clearTimeout },
  attempts: FENCE_ATTEMPTS,
  backoff,
  transient: TRANSIENT,
  waitMs: REGISTER_WAIT_MS,
  // A resource that asks for access and has none: tell the owner once.
  denied: FSXConsumers.accessHint(declaresGrants, (line) => console.log(line)),
  // A group reader's registration settles once the catalog is cached.
  ready: (name, entry, done) => {
    quick.registered(name, entry);
    if (!entry.grants.includes('groups.read')) return done();
    return Catalog.load(link, name, entry.instance, done);
  },
});

/**
 * The consumer entry for the invoking resource, or an error. A resource
 * seen for the first time starts registering now (server/consumers.js).
 */
function consumer() {
  const name = caller();
  if (!name) return { error: err('FORBIDDEN', 'no identifiable calling resource', 'never') };
  return { name, entry: consumers.ensure(name) };
}

on('onResourceStop', (name) => {
  if (name === SELF) {
    quick.stop();
    if (link) link.stop();
    return;
  }
  events.drop(name);
  quick.stopped(name);
  const entry = consumers.stopped(name);
  if (entry) fence('retire', { resource: name, instance: entry.instance });
});

// ------------------------------------------------------------- events

const events = FSXEvents.create({
  schedule: FSXTurns.soon,
  // A resource the core refused to register hears nothing, even through
  // registrations made before the refusal arrived.
  live: (name, instance) => {
    const entry = consumers.get(name);
    return Boolean(entry && entry.instance === instance && !entry.denied);
  },
});

/** The read grants of a registered consumer resource. */
function grantsOf(name) {
  const entry = consumers.get(name);
  return entry && entry.registered ? entry.grants : [];
}

/** Whether a registration's actor filter, if any, names this view. */
function watches(sub, record) {
  if (!sub.session) return true;
  return sub.session === record.sessionId && (sub.generation === null || sub.generation === record.generation);
}

/** Queue `event` for every registration, filtered by session if bound. */
function emit(event, payload, sessionId = null) {
  events.emit(event, (sub) => (sub.session && sub.session !== sessionId ? null : payload));
}

const Roster = FSXRoster.create();
// Player references (server/ids.js), fed by the same place/drop calls.
const Ids = FSXIds.create();
/** Fields scripts keep between reads (server/fresh.js). */
const Fresh = FSXFresh.create({
  get: (name) => (typeof GetConvarInt === 'function' ? GetConvarInt(name, 0) : GetConvar(name, '0')),
  set: (name, value) => SetConvar(name, value),
});

const Index = Object.freeze({
  place(record) { Roster.place(record); Ids.place(record); },
  drop(record) { Roster.drop(record); Ids.drop(record); },
});

/**
 * Tell observers and handlers that `fields` of a ready view changed;
 * `bagKnown` when the adapter already holds the bag the change left.
 */
function viewChanged(src, record, fields, bagKnown = false) {
  notify('changed', src, record, record.rev, fields, bagKnown);
  const actor = handleOf(record);
  events.emit('player.changed', (sub, name) => {
    if (!watches(sub, record)) return null;
    const grants = grantsOf(name);
    const shown = fields.filter((f) => FSXView.readable(grants, f) && (!sub.fields || sub.fields.includes(f)));
    return shown.length > 0 ? { actor, rev: String(record.rev), fields: shown } : null;
  });
}

const View = FSXView.create({
  lookup: (sessionId) => {
    const src = bySession.get(sessionId);
    const record = src === undefined ? null : players.get(src);
    return record ? { src, record } : null;
  },
  request: (kind, payload, cb) => (link ? link.request(kind, payload, {}, cb) : err('UNAVAILABLE', 'core link is not active', 'backoff')),
  rebind: (src, record, why) => rebind(src, record, why),
  changed: (src, record, _rev, fields) => {
    if (!quick.hold(src, record, fields)) viewChanged(src, record, fields);
  },
  resynced: (src, record, rev) => {
    notify('resynced', src, record);
    const actor = handleOf(record);
    events.emit('player.resynced', (sub) => (watches(sub, record) ? { actor, rev: String(rev) } : null));
  },
  mark,
  timers: { setTimeout, clearTimeout },
  index: Index,
});

function emitClosed(src, record, reason) {
  if (record.sessionId && (record.state === 'ready' || record.state === 'selecting' || record.state === 'loading')) {
    emit('player.closed', { source: src, actor: handleOf(record), reason }, record.sessionId);
    events.retire(record.sessionId, record.generation);
    notify('closed', src, record, reason);
  }
}

// ------------------------------------------------------------- calls

/** Resolve a handle captured earlier; a stale handle never moves. */
function current(handle) {
  if (!handle || typeof handle !== 'object') return null;
  const src = bySession.get(handle.sessionId);
  const record = src === undefined ? null : players.get(src);
  if (!record || record.generation !== handle.generation || record.sessionId !== handle.sessionId) return null;
  return { src, record };
}

function stillCurrent(at) {
  return players.get(at.src) === at.record && bySession.get(at.record.sessionId) === at.src;
}

function handleOf(record) {
  return Object.freeze({ sessionId: record.sessionId, generation: record.generation });
}

/**
 * Send one call for the invoking resource. The callback runs once on the
 * game thread unless the calling instance stopped meanwhile. `onValue`
 * turns a success into the caller's value, or returns `{ error }`.
 */
function call(method, handle, input, operationId, cb, onValue, opts = {}) {
  return callAs(consumer(), method, handle, input, operationId, cb, onValue, opts);
}

/**
 * `call` for a consumer resolved earlier (`consumer()` or `self()`): for
 * pages sent from a callback, where the invoking resource is gone.
 */
function callAs(who, method, handle, input, operationId, cb, onValue, opts = {}) {
  if (typeof cb !== 'function') return err('INVALID_ARGUMENT', 'a callback is required', 'fix');
  if (!link || !linkActive) return err('UNAVAILABLE', 'core link is not active', 'backoff');
  if (who.error) return who.error;
  const done = opts.ordered ? behind(who, cb) : cb;
  return send(who, { method, handle, input, operationId, cb: done, onValue, opts }, false);
}

/**
 * `cb`, run only after every notice already queued for this resource
 * instance when the answer arrives (`opts.ordered`): the
 * `inventory.container` notices a container call causes, and the
 * `vehicle.changed` notices a vehicle call causes, precede its result on
 * the wire and reach the handlers before its callback. Never for an
 * instance that stopped meanwhile.
 */
function behind(who, cb) {
  const { instance } = who.entry;
  return (value, error) => events.after(who.name, instance, () => {
    const entry = consumers.get(who.name);
    if (entry && entry.instance === instance) cb(value, error);
  });
}

/**
 * Send one resource-level call for a resolved consumer `who` (no sessionId or
 * generation; inventory.drops, inventory.catalog, vehicle.get and the calls,
 * with `opts.operationId` for a write or a receipt lookup). Like `call` it
 * waits for a registration in flight, is checked again after the wait and
 * never calls back a stopped instance; there is no handle, no view to settle
 * and no `requires`. Returns a local refusal or null.
 */
function callResource(who, method, input, cb, onValue, opts = {}) {
  if (typeof cb !== 'function') return err('INVALID_ARGUMENT', 'a callback is required', 'fix');
  if (!link || !linkActive) return err('UNAVAILABLE', 'core link is not active', 'backoff');
  if (who.error) return who.error;
  const done = opts.ordered ? behind(who, cb) : cb;
  return sendResource(who, { method, input, cb: done, onValue, operationId: opts.operationId }, false);
}

function sendResource(who, c, waited) {
  const { method, input, cb, onValue, operationId } = c;
  if (!link || !linkActive) return err('UNAVAILABLE', 'core link is not active', 'backoff');
  if (who.entry.denied) return err('FORBIDDEN', 'this resource is not configured for the core', 'never');
  if (!who.entry.registered) {
    if (waited || !who.entry.registering) return err('NOT_READY', 'resource is not registered yet', 'refresh');
    consumers.whenRegistered(who.name, who.entry, () => {
      const refused = sendResource(who, c, true);
      // Next turn, as in `send`: a later call cannot overtake a waiter.
      if (refused) setImmediate(() => { if (consumers.get(who.name) === who.entry) cb(null, refused); });
    }, () => cb(null, err('NOT_READY', 'resource registration did not finish in time', 'refresh')));
    return null;
  }
  const instance = who.entry.instance;
  const payload = { resource: who.name, instance, method, input };
  // A resource-level write and its receipt lookups.
  if (operationId !== undefined && operationId !== null) payload.operationId = operationId;
  const settled = quick.normal(who, method, input, operationId, null);
  const refused = link.request('call', payload, {}, (r) => {
    settled(r.error);
    const entry = consumers.get(who.name);
    if (!entry || entry.instance !== instance) return;
    if (r.error) {
      cb(null, r.error);
      return;
    }
    const out = onValue ? onValue(r.value) : { value: r.value };
    cb(out.error ? null : out.value, out.error || null);
  });
  if (refused) settled(refused);
  return refused || null;
}

/**
 * Call `c` for a resolved consumer. While the consumer's registration is
 * in flight, the call waits for it and is then checked again from the top;
 * a refusal at that point goes to the callback. A definite refusal (an
 * unconfigured resource) never waits.
 */
function send(who, c, waited) {
  const { method, handle, input, operationId, cb, onValue, opts } = c;
  if (!link || !linkActive) return err('UNAVAILABLE', 'core link is not active', 'backoff');
  if (who.entry.denied) return err('FORBIDDEN', 'this resource is not configured for the core', 'never');
  if (!who.entry.registered) {
    if (waited || !who.entry.registering) return err('NOT_READY', 'resource is not registered yet', 'refresh');
    if (!current(handle)) return err('STALE_SESSION', 'the handle is no longer current', 'refresh');
    consumers.whenRegistered(who.name, who.entry, () => {
      const refused = send(who, c, true);
      // Next turn: a call made in this callback cannot overtake a waiter.
      if (refused) setImmediate(() => { if (consumers.get(who.name) === who.entry) cb(null, refused); });
    }, () => cb(null, err('NOT_READY', 'resource registration did not finish in time', 'refresh')));
    return null;
  }
  const at = current(handle);
  if (!at) return err('STALE_SESSION', 'the handle is no longer current', 'refresh');
  // A repairing view blocks reads and gameplay; lifecycle and receipts stay.
  if (at.record.repair && !/^(character|operation)\./.test(method)) {
    return err('NOT_READY', 'the player view is being repaired', 'refresh');
  }
  if (opts.before) {
    const refusal = opts.before(at);
    if (refusal) return refusal;
  }
  const payload = {
    resource: who.name,
    instance: who.entry.instance,
    sessionId: at.record.sessionId,
    generation: at.record.generation,
    method,
    input,
  };
  if (operationId !== undefined && operationId !== null) payload.operationId = operationId;
  const instance = who.entry.instance;
  const settled = quick.normal(who, method, input, operationId, at.record);
  const refused = link.request('call', payload, { onRequestId: opts.onRequestId }, (r) => {
    settled(r.error);
    const entry = consumers.get(who.name);
    const delivered = entry && entry.instance === instance;
    if (r.error) {
      if (opts.onError) opts.onError(at, r.error);
      if (delivered) cb(null, r.error);
      return;
    }
    // A success that changed the caller's view waits for that revision.
    if (r.requires && View.settle(at, r.requires, stillCurrent(at)) !== null) {
      const unknown = err('OUTCOME_UNKNOWN', 'the view never reached the required revision; resolve the operation', 'resolve');
      if (typeof operationId === 'string') unknown.operationId = operationId;
      if (delivered) cb(null, unknown);
      return;
    }
    if (!stillCurrent(at)) {
      // A durable answer still tells what happened to the operation: the
      // caller settles it by ID instead of reading a refusal.
      if (typeof operationId === 'string' && method !== 'operation.get') {
        const unknown = err('OUTCOME_UNKNOWN', 'the player left before the answer arrived; resolve the operation', 'resolve');
        unknown.operationId = operationId;
        if (delivered) cb(null, unknown);
        return;
      }
      if (delivered) cb(null, err('STALE_SESSION', 'the player left or was rebound', 'refresh'));
      return;
    }
    const out = onValue ? onValue(r.value, at) : { value: r.value };
    if (!out.error && at.record.state === 'ready') notify('answered', method, at.src, at.record, input, out.value);
    if (delivered) cb(out.error ? null : out.value, out.error || null);
  });
  // A local refusal sent nothing, so there is nothing to fence.
  if (refused) settled(refused);
  return refused || null;
}

function onSnapshot(snap) {
  if (snap.syncId[0] === 'r') return View.snapshot(snap);
  const src = bySession.get(snap.sessionId);
  const record = src === undefined ? null : players.get(src);
  const p = record && record.pendingSelect;
  if (!p || p.syncId !== snap.syncId) return;
  p.view = FSXView.install(snap.view);
  p.rev = BigInt(snap.rev);
  p.isNew = snap.isNew === true;
  p.generation = snap.generation;
  link.request('installed', { sessionId: snap.sessionId, generation: snap.generation, syncId: snap.syncId, rev: snap.rev }, {}, () => {});
}

// ------------------------------------------------------------- containers

/** A changed stash, drop or vehicle part as handlers get it: the position in metres. */
function containerNotice(c) {
  const container = { kind: c.container.kind, id: c.container.id };
  if (Object.hasOwn(c.container, 'characterId')) container.characterId = c.container.characterId;
  if (Object.hasOwn(c.container, 'part')) container.part = c.container.part;
  const notice = { container, version: c.version, closed: c.closed };
  if (Object.hasOwn(c, 'position')) {
    // Canonical decimal strings, checked by server/wire.js.
    notice.position = { x: Number(c.position.x), y: Number(c.position.y), z: Number(c.position.z) };
    notice.bucket = c.bucket;
  }
  return Object.freeze(notice);
}

/**
 * One `containers` frame, in stream order: ahead of the result of the call
 * that caused it, or on its own from the core's drop timer. Each entry is
 * one `inventory.container` notice for every registration of a registered
 * resource holding inventory.read; a stash only for resources whose
 * registration lists it, and a runtime stash for the resource that defined
 * it and for those listing `@<that resource>`. A notice authorizes nothing.
 */
function onContainers(changed) {
  for (const c of changed.containers) {
    const notice = containerNotice(c);
    const stash = c.container.kind === 'stash' ? c.container.id : null;
    const definer = c.container.resource;
    const opens = (entry, name) => stash === null || entry.stashes.includes(stash)
      || (definer !== undefined && (name === definer || entry.stashes.includes(`@${definer}`)));
    events.emit('inventory.container', (sub, name) => {
      const entry = consumers.get(name);
      if (!entry || !entry.registered || entry.denied || !entry.grants.includes('inventory.read')) return null;
      return opens(entry, name) ? notice : null;
    });
  }
}

/**
 * A data change is a hint, never a value; route by namespace owner or
 * allowlist. An event without a character is a world namespace's
 * (`world.data`), routed by the shared grants.
 */
function onData(changed) {
  for (const e of changed.events) {
    notify('data', e);
    const world = !Object.hasOwn(e, 'characterId');
    const notice = Object.freeze(world
      ? { namespace: e.namespace, key: e.key, version: e.version }
      : { characterId: e.characterId, namespace: e.namespace, key: e.key, version: e.version });
    const [write, read] = world ? ['data.write_shared', 'data.read_shared'] : ['data.write', 'data.read'];
    events.emit(world ? 'world.data' : 'character.data', (_sub, name) => {
      const entry = consumers.get(name);
      if (!entry || !entry.registered || entry.denied) return null;
      const owns = name === e.namespace && entry.grants.includes(write);
      const allowed = entry.grants.includes(read) && entry.dataRead.includes(e.namespace);
      return owns || allowed ? notice : null;
    });
  }
}

/**
 * One `vehicles` frame, in stream order ahead of the result of the call
 * that caused it: each changed vehicle is one `vehicle.changed` notice `{
 * vehicleId, version, stored, owner, ownerKind, plate, minGrade?,
 * deregistered? }` for every registration of a registered resource holding
 * vehicle.read; `minGrade` for a group owner, `deregistered` only as true. A
 * notice authorizes nothing: read the vehicle again.
 */
function onVehicles(changed) {
  for (const v of changed.vehicles) {
    const notice = {
      vehicleId: v.vehicleId, version: v.version, stored: v.stored, owner: v.owner, ownerKind: v.ownerKind, plate: v.plate,
    };
    if (Object.hasOwn(v, 'minGrade')) notice.minGrade = v.minGrade;
    if (v.deregistered === true) notice.deregistered = true;
    granted('vehicle.changed', Object.freeze(notice), 'vehicle.read');
  }
}

/** Queue `notice` as `event` for every registered resource holding `grant`. */
function granted(event, notice, grant) {
  events.emit(event, (_sub, name) => {
    const entry = consumers.get(name);
    if (!entry || !entry.registered || entry.denied || !entry.grants.includes(grant)) return null;
    return notice;
  });
}

// ------------------------------------------------------------- money

/** A money event as handlers get it: the wire fields without `event`. */
function moneyNotice(e) {
  const notice = {};
  for (const [k, v] of Object.entries(e)) if (k !== 'event') notice[k] = v;
  return Object.freeze(notice);
}

/**
 * One `money` frame, in stream order: ahead of the result of the call
 * that caused it, or on its own from the core's payroll timer. Each event
 * is one `money.payroll`, `invoice.changed` or `money.changed` notice,
 * named by its event, for every registration of a registered resource
 * holding money.read. A `money.changed` registration with an actor filter
 * hears only postings whose `characterId` or `actorId` is that actor's
 * character. A notice authorizes nothing.
 */
function onMoney(money) {
  for (const e of money.events) {
    const notice = moneyNotice(e);
    events.emit(e.event, (sub, name) => {
      const entry = consumers.get(name);
      if (!entry || !entry.registered || entry.denied || !entry.grants.includes('money.read')) return null;
      if (sub.characterId && e.characterId !== sub.characterId && e.actorId !== sub.characterId) return null;
      return notice;
    });
  }
}

// ------------------------------------------------------------- identity

/** The grants that hear each `identity` event. */
const IDENTITY_GRANTS = Object.freeze({
  'license.changed': ['licenses.read'],
  'character.created': ['character.select', 'character.events'],
  'character.deleted': ['character.select', 'character.events'],
});

/**
 * One `identity` frame, in stream order ahead of the result of the call
 * that caused it: each event is one notice, named by its event, for every
 * registration of a registered resource holding one of its grants. A
 * notice authorizes nothing.
 */
function onIdentity(frame) {
  for (const e of frame.events) {
    const notice = moneyNotice(e);
    const grants = IDENTITY_GRANTS[e.event] || [];
    events.emit(e.event, (_sub, name) => {
      const entry = consumers.get(name);
      if (!entry || !entry.registered || entry.denied) return null;
      return grants.some((g) => entry.grants.includes(g)) ? notice : null;
    });
  }
}

/**
 * After a committed `moderation.banAny`: drop every joined player of the
 * banned account, by its redacted reference, with `text`. Observers hear
 * `banned(accountRef, sources)`. Returns the sources.
 */
function dropAccount(accountRef, text) {
  if (typeof accountRef !== 'string' || accountRef === '') return [];
  const sources = [];
  for (const [src, record] of players) {
    if (record.accountRef === accountRef && record.state !== 'closed') sources.push(src);
  }
  for (const src of sources) DropPlayer(String(src), text);
  notify('banned', accountRef, sources);
  return sources;
}

/** Errors after which the core's generation for this player is unknown. */
const UNCERTAIN = new Set(['OUTCOME_UNKNOWN', 'DEADLINE_EXCEEDED', 'UNAVAILABLE']);

/**
 * After a select or logout fails without a definite answer, the core may
 * have moved to another generation: fence the binding and bind again. A
 * definite refusal (FORBIDDEN, NOT_READY, ...) changed nothing.
 */
function fenceAfter(at, error) {
  at.record.pendingSelect = null;
  if (linkActive && stillCurrent(at) && UNCERTAIN.has(error.code)) {
    rebind(at.src, at.record, `select or logout failed: ${error.code}`);
  }
}

const api = {
  /**
   * A selecting-account handle for a player, or null. Local. Only a
   * registered resource holding `character.select` may capture one.
   */
  fsxAccount(source) {
    const who = consumer();
    if (who.error || who.entry.denied || !who.entry.registered) return null;
    if (!who.entry.grants.includes('character.select')) return null;
    const record = players.get(finalSource(source));
    return record && record.state === 'selecting' ? handleOf(record) : null;
  },
  /**
   * The bound player's redacted account reference, or null. Local; needs no
   * grant. Stable per account and world, never the license.
   */
  fsxAccountRef(source) {
    const record = players.get(finalSource(source));
    return record && record.state !== 'closed' && typeof record.accountRef === 'string' ? record.accountRef : null;
  },
  /**
   * The account's character slots, as the core reported at this player's
   * bind; a change takes effect at the next bind. Null for a player not
   * bound. Local; needs no grant.
   */
  fsxAccountSlots(source) {
    const record = players.get(finalSource(source));
    return record && record.state !== 'closed' && Number.isInteger(record.slots) ? record.slots : null;
  },
  /** Whether those slots were set for this account alone. Local; needs no grant. */
  fsxAccountSlotsOwn(source) {
    const record = players.get(finalSource(source));
    return Boolean(record && record.state !== 'closed' && record.ownSlots);
  },
  /** A ready character handle for a player, or null. Local. */
  fsxActor(source) {
    const record = players.get(finalSource(source));
    return record && record.state === 'ready' ? handleOf(record) : null;
  },
  /** A copied granted field (or the default view) of a ready player. Local. */
  fsxPlayer(handleOrSource, field) {
    const who = consumer();
    if (who.error) return [null, who.error];
    if (!who.entry.registered) return [null, err('NOT_READY', 'resource is not registered yet', 'refresh')];
    let record;
    let src;
    if (handleOrSource !== null && typeof handleOrSource === 'object') {
      const at = current(handleOrSource);
      if (!at) return [null, err('STALE_SESSION', 'the handle is no longer current', 'refresh')];
      ({ record, src } = at);
    } else {
      src = finalSource(handleOrSource);
      record = players.get(src);
    }
    if (!record || record.state !== 'ready' || !record.view || record.repair) {
      return [null, err('NOT_READY', 'character is not ready', 'refresh')];
    }
    const out = FSXView.read(record.view, record.rev, who.entry.grants, field);
    // The source: the SDK keeps the value until fsx_view_<source % 256> changes.
    if (out[1] === null) {
      Fresh.reading(src, record);
      out.push(Number(src));
    }
    return out;
  },
  /** An ordered read of one granted field: `{ value, rev }`. */
  fsxReadFresh(handle, field, cb) {
    const who = consumer();
    if (who.error) return who.error;
    if (!Object.hasOwn(FSXView.READ, field)) return err('INVALID_ARGUMENT', 'field must be profile, session, job, groups, balance, accounts, inventory, status, primaries or licenses', 'fix');
    const forbidden = () => (FSXView.readable(who.entry.grants, field) ? null : err('FORBIDDEN', 'this resource may not read that field', 'never'));
    if (who.entry.registered && forbidden()) return forbidden();
    // `before` checks again once the grants are known, after any wait.
    return call('readFresh', handle, { field }, null, cb, (v) => (field === 'job' && v.value === null
      ? { error: err('NO_JOB', 'no primary job', 'never') }
      : { value: { value: field === 'session' ? FSXView.sessionValue(v.value) : v.value, rev: v.rev } }), { before: forbidden });
  },
  /** The source a current handle belongs to, or null. Local; grants nothing. */
  fsxSource(handle) {
    const at = current(handle);
    return at ? at.src : null;
  },
  /**
   * A new operation ID in the open era: `[id, null]`, or `[null, err]` with
   * UNAVAILABLE while the core link is down or STALE_SESSION for a handle
   * that is no longer current. Local; sends nothing.
   */
  fsxOperationNew(handle) {
    const down = () => [null, err('UNAVAILABLE', 'core link is not active', 'backoff')];
    if (!link || !linkActive) return down();
    // Without a handle: an ID for a resource-level write.
    const resourceLevel = handle === undefined || handle === null;
    if (!resourceLevel && !current(handle)) return [null, err('STALE_SESSION', 'the handle is no longer current', 'refresh')];
    const id = link.newOperationId();
    if (id && !resourceLevel) quick.mint(id, current(handle).record);
    return id ? [id, null] : down();
  },
  /**
   * The first 56 characters of operation IDs only this caller makes: it adds
   * a count of 12 hex digits, from 1 up, until `fsx_core:ended` comes
   * without a session. With it a key only this caller gets, which stands
   * for it in `fsxQuickNow`: `[block, key]`, or null while the link is down.
   */
  fsxOperationBlock() {
    const who = consumer();
    const id = who.error || !link || !linkActive ? null : link.newOperationId();
    if (!id) return null;
    const block = id.slice(0, 56);
    return [block, quick.block(block, who)];
  },
  /** The ID alone, or null for either refusal. Kept for existing callers. */
  fsxNewOperationId(handle) {
    const at = current(handle);
    const id = at && link ? link.newOperationId() : null;
    if (id) quick.mint(id, at.record);
    return id;
  },
  fsxCharacterList(handle, cb) {
    return call('character.list', handle, {}, null, cb, (v) => ({ value: v.characters }));
  },
  fsxCharacterCreate(handle, input, operationId, cb) {
    const clean = { slot: input && input.slot };
    if (input && input.displayName !== undefined) clean.displayName = input.displayName;
    if (input && input.profile !== undefined) clean.profile = input.profile;
    // Its `character.created` notice reaches the handlers first.
    return call('character.create', handle, clean, operationId, cb, null, { ordered: true });
  },
  fsxCharacterSetProfile(handle, input, operationId, cb) {
    return call('character.setProfile', handle, {
      characterId: input && input.characterId,
      profile: input && input.profile,
    }, operationId, cb);
  },
  fsxCharacterDelete(handle, input, operationId, cb) {
    return call('character.delete', handle, { characterId: input && input.characterId }, operationId, cb, null, { ordered: true });
  },
  fsxCharacterSelect(handle, characterId, cb) {
    return call('character.select', handle, { characterId }, null, cb, (v, at) => {
      const p = at.record.pendingSelect;
      at.record.pendingSelect = null;
      if (!p || !p.view || p.generation !== v.generation) {
        // The view for this generation never arrived: do not report ready.
        fenceAfter(at, err('OUTCOME_UNKNOWN', 'snapshot missing', 'resolve'));
        return { error: err('OUTCOME_UNKNOWN', 'the character view did not arrive; try again', 'refresh') };
      }
      ended(at.record.sessionId);
      at.record.generation = v.generation;
      at.record.view = p.view;
      at.record.rev = p.rev;
      at.record.state = 'ready';
      Index.place(at.record);
      notify('loaded', at.src, at.record);
      const actor = handleOf(at.record);
      // `isNew` on the first selection of a character ever.
      emit('player.loaded', { source: at.src, actor, revision: String(p.rev), isNew: p.isNew === true }, at.record.sessionId);
      return { value: actor };
    }, {
      before: (at) => (at.record.pendingSelect ? err('NOT_READY', 'a selection is already in progress', 'refresh') : null),
      onRequestId: (requestId) => {
        // The select's request ID is the sync ID of the snapshot it produces.
        const target = current(handle);
        if (target) target.record.pendingSelect = { syncId: requestId, view: null, generation: null };
      },
      onError: (at, error) => fenceAfter(at, error),
    });
  },
  fsxCharacterLogout(handle, cb) {
    return call('character.logout', handle, {}, null, cb, (v, at) => {
      emitClosed(at.src, at.record, 'logout');
      View.closed(at.record);
      ended(at.record.sessionId);
      at.record.generation = v.generation;
      at.record.view = null;
      at.record.rev = null;
      at.record.pendingSelect = null;
      at.record.state = 'selecting';
      return { value: handleOf(at.record) };
    }, { onError: (at, error) => fenceAfter(at, error) });
  },
  /** Without a handle: the resource's own resource-level operation. */
  fsxOperationGet(handle, operationId, cb) {
    if (handle === undefined || handle === null) {
      return callResource(consumer(), 'operation.get', {}, cb, null, { operationId });
    }
    return call('operation.get', handle, {}, operationId, cb);
  },
  fsxOperationResolve(handle, operationId, cb) {
    if (handle === undefined || handle === null) {
      return callResource(consumer(), 'operation.resolve', {}, cb, null, { operationId });
    }
    return call('operation.resolve', handle, {}, operationId, cb);
  },
  /** One page of this resource's receipts for the actor, newest first. */
  fsxOperationRecent(handle, cursor, cb) {
    const input = typeof cursor === 'string' && cursor.length > 0 ? { cursor } : {};
    return call('operation.recent', handle, input, null, cb);
  },
  /** Register a local event handler; returns its ID, or an error. */
  fsxOn(event, handler, filter) {
    const who = consumer();
    if (who.error) return { error: who.error };
    if (who.entry.denied) return { error: err('FORBIDDEN', 'this resource is not configured for the core', 'never') };
    if (typeof event !== 'string' || !FSXEvents.NAMES.includes(event)) {
      return { error: err('INVALID_ARGUMENT', 'unknown event', 'fix') };
    }
    if (typeof handler !== 'function') return { error: err('INVALID_ARGUMENT', 'handler must be a function', 'fix') };
    const sub = { event, handler, session: null, generation: null, fields: null, characterId: null };
    if (filter !== undefined && filter !== null) {
      const allowed = event === 'player.changed' ? ['actor', 'fields'] : ['actor'];
      const filtered = event.startsWith('player.') || event === 'money.changed';
      if (typeof filter !== 'object' || !filtered || Object.keys(filter).some((k) => !allowed.includes(k))) {
        return { error: err('INVALID_ARGUMENT', 'unsupported filter', 'fix') };
      }
      if (filter.actor !== undefined && filter.actor !== null) {
        const at = current(filter.actor);
        if (!at) return { error: err('STALE_SESSION', 'the filter handle is no longer current', 'refresh') };
        sub.session = at.record.sessionId;
        // A view watch retires with its generation.
        if (event === 'player.changed' || event === 'player.resynced') sub.generation = at.record.generation;
        if (event === 'money.changed') {
          // The actor's character at registration; the watch retires with
          // that generation, as a view watch does.
          const view = at.record.state === 'ready' ? at.record.view : null;
          const characterId = view && view.profile && view.profile.characterId;
          if (typeof characterId !== 'string') return { error: err('NOT_READY', 'character is not ready', 'refresh') };
          sub.generation = at.record.generation;
          sub.characterId = characterId;
        }
      }
      if (Object.hasOwn(filter, 'fields')) {
        const wanted = FSXView.interests(filter.fields, who.entry.grants, who.entry.registered);
        if (wanted.error) return { error: wanted.error };
        sub.fields = wanted.fields;
      }
    }
    const id = events.add(who.name, who.entry.instance, sub);
    if (id === null) return { error: err('OVERLOADED', 'too many registrations for this resource', 'backoff') };
    return { id };
  },
  /** Remove a registration. Idempotent. */
  fsxOff(id) {
    const who = consumer();
    if (who.error) return false;
    return events.remove(who.name, id);
  },
  fsxStatus() {
    const status = { link: link ? link.state() : 'unavailable', players: players.size, binding: bindQueue.length + bindsInFlight };
    // Only with `set fsx_profile true`: delivery wait and run times.
    const delivery = link && typeof link.profile === 'function' ? link.profile() : null;
    if (delivery) status.delivery = delivery;
    return status;
  },
  /** Register the calling resource now: `announce` in server/consumers.js. */
  fsxRegister(cb) {
    const who = consumer();
    return who.error ? who.error : consumers.announce(who.name, who.entry, cb);
  },
};

for (const [name, fn] of Object.entries(api)) exports(name, fn);

// server/gameplay.js adds its exports on these call paths; the extensions
// also observe players and call as fsx_core itself (`self`).
globalThis.FSXAdapter = Object.freeze({
  call, callAs, callResource, err, consumer, current, roster: Roster, ids: Ids, handleOf, mark, catalog: Catalog, granted, dropAccount,
  observe: (o) => { observers.push(o); },
  viewChanged,
  /** What a script keeps of `record` is no longer current (server/fresh.js). */
  outdated: (record) => Fresh.changed(record),
  /** Work put off until a view is read (server/fresh.js), and doing it now. */
  later: (work) => Fresh.later(work),
  now: () => Fresh.now(),
  /** A ready player record of nobody, with `view`; no table holds it. */
  scratch: (view) => Object.assign(newRecord(''), { state: 'ready', view: Object.freeze(view) }),
  /** What it is told now it may keep until then. */
  reading: (src, record) => Fresh.reading(src, record),
  /** server/quick.js takes its place in the call paths. */
  quick: (hooks) => { quick = hooks; },
  /** One request of the adapter itself: a local refusal or null. */
  request: (kind, payload, opts, cb) => (link ? link.request(kind, payload, opts, cb) : err('UNAVAILABLE', 'core link is not active', 'backoff')),
  /** Send what `fn` requests as one write. */
  together: (fn) => (link ? link.together(fn) : fn()),
  /** Whether the link takes new calls: active and not draining. */
  steady: () => Boolean(link && linkActive && link.state() === 'active'),
  /** Queue an adapter event for every registration (`server.shutdown`). */
  emit: (event, payload) => emit(event, payload),
  self: () => ({ name: SELF, entry: consumers.ensure(SELF) }),
  /** Whether a consumer resolved earlier is still that running, registered instance. */
  alive: (who) => Boolean(who && who.entry && consumers.get(who.name) === who.entry && who.entry.registered && !who.entry.denied),
  /** The running, registered instance of a resource by name, or null. */
  running: (name) => {
    const entry = consumers.get(name);
    return entry && entry.registered && !entry.denied ? { name, entry } : null;
  },
  active: () => linkActive,
  player: (src) => players.get(finalSource(src)) || null,
  sourceOf: (sessionId) => (bySession.has(sessionId) ? bySession.get(sessionId) : null),
  /** Whether an account (its license) has a joined player now. */
  live: (license) => {
    for (const record of players.values()) if (record.license === license && record.state !== 'closed') return true;
    return false;
  },
});

// ------------------------------------------------------------- link

function onState(state, detail) {
  mark('link', { state, reason: detail.reason || null });
  const wasActive = linkActive;
  linkActive = state === 'active' || state === 'draining';
  if (state === 'active' && !wasActive) {
    Catalog.clear(); // a new link may answer a reloaded configuration
    consumers.linkUp(); // a new link starts with empty registries on the core
    bindsInFlight = 0;
    notify('linked', detail.adapter || null);
    ended();
    rebindAll();
  }
  if (linkActive !== wasActive) {
    emit('core.availability', { ready: linkActive, reason: linkActive ? null : String(detail.reason || state) });
  }
  if (!linkActive && wasActive) {
    for (const [src, record] of players) emitClosed(src, record, 'link');
    for (const record of players.values()) {
      View.closed(record);
      record.state = 'queued';
      record.view = null;
      record.rev = null;
      record.pendingSelect = null;
      record.sessionId = null;
    }
    bySession.clear();
    ended();
    consumers.linkDown(); // a waiting call is answered UNAVAILABLE
  }
}

function openLink() {
  const l = Link.createLink({
    world: bundle.world,
    port: bundle.port,
    ca: bundle.ca,
    cert: bundle.cert,
    key: bundle.key,
    required: ['identity'],
    schedule: FSXTurns.soon,
    before: () => quick.flush(),
    // Opt-in delivery timing for diagnostics, shown by fsxStatus.
    profile: GetConvar('fsx_profile', 'false') === 'true',
    // Hooks from a replaced link are ignored.
    onSnapshot: (snap) => { if (link === l) onSnapshot(snap); },
    onChanges: (batch) => { if (link === l) View.apply(batch); },
    onContainers: (changed) => { if (link === l) onContainers(changed); },
    onData: (changed) => { if (link === l) onData(changed); },
    accepts: accepted,
    onAudit: (entry) => { if (link === l) notify('audit', entry); },
    onVehicles: (changed) => { if (link === l) onVehicles(changed); },
    onMoney: (money) => { if (link === l) onMoney(money); },
    onIdentity: (identity) => { if (link === l) onIdentity(identity); },
    onState: (state, detail) => { if (link === l) onState(state, detail); },
    log: (event, fields) => mark(event, { detail: fields }),
  });
  link = l;
  l.start();
}

/** Fence everything by replacing the link: the core closes the old link's bindings. */
function resetLink(reason) {
  mark('link.reset', { reason });
  const old = link;
  link = null;
  onState('backoff', { reason: 'reset' });
  if (old) old.stop();
  openLink();
}

function start() {
  const c = credential();
  if (c.error) {
    mark('adapter', { ready: false, reason: c.error, node: process.versions.node });
    return;
  }
  bundle = c.bundle;
  FSXExpiry.watch({ pems: [bundle.ca, bundle.cert], print: (line) => console.log(line), now: Date.now, setInterval, crypto });
  openLink();
  mark('adapter', { ready: true, node: process.versions.node, world: bundle.world });
}

start();
})();
