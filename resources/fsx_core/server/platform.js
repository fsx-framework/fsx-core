// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * Platform services, wired to FXServer and the adapter. Loads last, after the
 * pure modules it wires: server/buckets.js (routing buckets), server/cron.js
 * (the scheduler) and server/fanout.js (client fan-out and game-event
 * limits).
 *
 * - Exports for the SDK: fsxBucketSet, fsxBucketGet, fsxBucketPlayers,
 *   fsxBucketSetEntity, fsxBucketLockdown, fsxCron, fsxCronCancel and
 *   fsxTriggerClients. The owner is always GetInvokingResource().
 * - FSX.buckets.set of a ready player also saves the bucket with
 *   `session.save` as the calling resource when it holds `session.write`
 *   (best effort: one retry after OVERLOADED, then a console mark), so the
 *   `session.bucket` field follows; `options.save = false` skips it.
 * - Game-event limits come from the ConVar `fsx_event_limits`, read once
 *   at start; drops are logged under `fsx_event_limits_log` (default
 *   `moderation`) through the script-log path of FSX.log.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope (left unindented).
 */
(() => {
const A = globalThis.FSXAdapter;
const SELF = GetCurrentResourceName();
const native = (name) => (typeof globalThis[name] === 'function' ? globalThis[name] : null);
const emitNet = native('emitNet') || native('TriggerClientEvent');
const SYNC_MS = 5000;
const SAVE_RETRY_MAX_MS = 5500;

function finalSource(value) {
  const n = Number(value);
  return Number.isInteger(n) && n > 0 && n <= 2147483647 ? n : null;
}

function online() {
  const list = typeof getPlayers === 'function' ? getPlayers() : [];
  return list.map(finalSource).filter((s) => s !== null);
}

function invoker() {
  const name = GetInvokingResource();
  return typeof name === 'string' && name.length > 0 && name !== SELF ? name : null;
}

const forbidden = () => A.err('FORBIDDEN', 'no identifiable calling resource', 'never');

// ------------------------------------------------------------- buckets

const call = (name, ...args) => {
  const fn = native(name);
  return fn ? fn(...args) : undefined;
};

const buckets = FSXBuckets.create({
  setPlayer: (src, b) => call('SetPlayerRoutingBucket', String(src), b),
  getPlayer: (src) => call('GetPlayerRoutingBucket', String(src)),
  setEntity: (e, b) => call('SetEntityRoutingBucket', e, b),
  getEntity: (e) => call('GetEntityRoutingBucket', e),
  exists: (e) => Boolean(call('DoesEntityExist', e)),
  setLockdown: (b, mode) => call('SetRoutingBucketEntityLockdownMode', b, mode),
  setPopulation: (b, on) => call('SetRoutingBucketPopulationEnabled', b, on),
  joined: (src) => online().includes(src),
  online,
});
for (const src of online()) buckets.joined(src);
const bucketSync = setInterval(() => buckets.sync(), SYNC_MS);

/** Save `bucket` as `session.bucket` for a ready player, as the calling resource. */
function saveBucket(src, bucket) {
  const who = A.consumer();
  const record = A.player(src);
  if (who.error || !who.entry.registered || !who.entry.grants.includes('session.write')) return;
  if (!record || record.state !== 'ready' || !record.sessionId) return;
  const handle = A.handleOf(record);
  const send = (retried) => A.callAs(who, 'session.save', handle, { bucket }, null, (v, e) => {
    if (!e) return;
    if (!retried && e.code === 'OVERLOADED') {
      const wait = Math.min(SAVE_RETRY_MAX_MS, Math.max(0, Number(e.retryAfterMs) || SAVE_RETRY_MAX_MS));
      setTimeout(() => {
        const now = A.player(src);
        if (now === record && record.state === 'ready' && buckets.get(src) === bucket) send(true);
      }, wait);
      return;
    }
    A.mark('buckets.save_failed', { source: src, code: e.code });
  });
  const refused = send(false);
  if (refused) A.mark('buckets.save_failed', { source: src, code: refused.code });
}

// ------------------------------------------------------------- cron

const cron = FSXCron.create({
  now: () => Date.now(),
  timers: { setTimeout, clearTimeout },
  run: (owner, fn, info) => fn(info),
  mark: A.mark,
});

// ------------------------------------------------------------- fan-out

const fanout = FSXFanout.create({
  send: (event, target, args) => { if (emitNet) emitNet(event, target, ...args); },
  online,
  schedule: setImmediate,
});

// ------------------------------------------------------------- game-event limits

const limitProblems = [];
const limits = FSXFanout.parseLimits(GetConvar('fsx_event_limits', ''), limitProblems);
for (const problem of limitProblems) A.mark('events.limit_problem', { problem });
const limitCategory = (() => {
  const c = String(GetConvar('fsx_event_limits_log', 'moderation') || '').trim();
  return /^[a-z][a-z0-9_]{0,31}$/.test(c) ? c : 'moderation';
})();
const limiter = FSXFanout.limiter({
  limits,
  now: () => Date.now(),
  report: (event, src, dropped) => {
    A.mark('events.dropped', { name: event, source: src, dropped });
    const ext = globalThis.FSXExtensions;
    if (ext) {
      ext.scriptLog(limitCategory, {
        title: 'Game events dropped',
        Event: event,
        Player: ext.nameOf(src),
        Dropped: dropped,
      });
    }
  },
});
const cancel = native('CancelEvent');
for (const event of limiter.events()) {
  on(event, (sender) => {
    const src = finalSource(sender !== undefined && sender !== null && typeof sender !== 'object' ? sender : global.source);
    if (src !== null && !limiter.allow(event, src) && cancel) cancel();
  });
}
if (limits.size > 0) A.mark('events.limits', { events: limiter.events(), log: limitCategory });

// ------------------------------------------------------------- FXServer

on('playerJoining', () => {
  const src = finalSource(global.source);
  if (src !== null) buckets.joined(src);
});

on('playerDropped', () => {
  const src = finalSource(global.source);
  if (src === null) return;
  buckets.dropped(src);
  limiter.dropPlayer(src);
});

on('onResourceStop', (name) => {
  if (name === SELF) {
    clearInterval(bucketSync);
    return;
  }
  cron.dropOwner(name);
});

const api = {
  /** Move a joined player to a routing bucket: null or an error. */
  fsxBucketSet(source, bucket, options) {
    if (!invoker()) return forbidden();
    const opts = Array.isArray(options) && options.length === 0 ? null : options;
    if (opts !== undefined && opts !== null && (typeof opts !== 'object' || Array.isArray(opts))) {
      return A.err('INVALID_ARGUMENT', 'options must be a table', 'fix');
    }
    const src = finalSource(source);
    const problem = buckets.set(src === null ? -1 : src, bucket, opts ? { lockdown: opts.lockdown, population: opts.population } : null);
    if (problem) return problem;
    if (!(opts && opts.save === false)) saveBucket(src, bucket);
    return null;
  },
  /** A joined player's routing bucket, or null. */
  fsxBucketGet(source) {
    const src = finalSource(source);
    return invoker() && src !== null ? buckets.get(src) : null;
  },
  /** The joined players in a bucket, by source: `[list, err]`. */
  fsxBucketPlayers(bucket) {
    if (!invoker()) return [null, forbidden()];
    const list = buckets.players(bucket);
    return list ? [list, null] : [null, A.err('INVALID_ARGUMENT', 'bucket must be 0 to 2147483647', 'fix')];
  },
  /** Move a server entity to a routing bucket: null or an error. */
  fsxBucketSetEntity(entity, bucket, options) {
    return invoker() ? buckets.setEntity(entity, bucket, options) : forbidden();
  },
  /** A bucket's entity lockdown mode and population: null or an error. */
  fsxBucketLockdown(bucket, mode, population) {
    return invoker() ? buckets.lockdown(bucket, mode, population) : forbidden();
  },
  /** Schedule `fn(info)` for the calling resource: `[id, err]`. */
  fsxCron(spec, fn) {
    const owner = invoker();
    return owner ? cron.add(owner, spec, fn) : [null, forbidden()];
  },
  /** Cancel the calling resource's job. Idempotent. */
  fsxCronCancel(id) {
    const owner = invoker();
    return owner ? cron.cancel(owner, id) : false;
  },
  /** One client event to many players: `[count, err]`. */
  fsxTriggerClients(event, sources, args) {
    return invoker() ? fanout.trigger(event, sources, args) : [null, forbidden()];
  },
};

for (const [name, fn] of Object.entries(api)) exports(name, fn);
if (typeof module === 'object' && module && module.exports) module.exports = api;
})();
