// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * The adapter extensions, wired to FXServer and the adapter.
 * Loads last, after server/adapter.js and the pure modules it wires:
 * server/clientsync.js (client SDK fields), server/rpc.js (client RPC and
 * server asks), server/suggest.js (chat suggestions), server/principals.js
 * (ACE principals), server/logs.js (Discord log sinks and script logs)
 * and server/gate.js (connection gates), and uses server/items.js for the
 * client `inventory` field.
 *
 * - Settings: the `[adapter]` settings arrive with each link's welcome
 *   (`linked`); nothing here reads them from FXServer. Until the first
 *   link, no client field is pushed, no principal added and connections
 *   wait for the gate (server/gate.js).
 * - Net events: `fsx_core:client:request` (a client SDK asks for its own
 *   fields), `fsx_core:rpc` (a client calls an RPC) and
 *   `fsx_core:ask:reply` (a client answers a server ask). Each acts only
 *   for the runtime's source. Messages go to that one client:
 *   `fsx_core:client`, `fsx_core:rpc:reply` and `fsx_core:ask`.
 * - Exports for the SDK: fsxRpcRegister, fsxRpcUnregister, fsxRpcAsk,
 *   fsxSuggest, fsxUnsuggest and fsxLog. The owner is always
 *   GetInvokingResource(), never an argument.
 * - Gates read their ConVars once, at start: restart
 *   fsx_core after changing them. The console commands `fsx_close
 *   [message]` and `fsx_open` switch closed mode at runtime.
 * - Principals run `add_principal` and `remove_principal`, which need
 *   `add_ace resource.fsx_core command.add_principal allow` and the same
 *   for `command.remove_principal` in server.cfg.
 * - Log sinks read the ConVars `fsx_log_webhook_<category>` once, at
 *   start; restart fsx_core after changing them. The URL is never logged.
 * - The connection queue (server/queue.js) takes each
 *   connection the gate admitted while `fsx_queue` is on; its ConVars are
 *   read once, at start.
 * - txAdmin's announcement, scheduled restart and shutdown events
 *   (server/txadmin.js) become notifications, a lockdown and a session
 *   save.
 * - A native this server build lacks turns its feature off.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope (left unindented).
 */
(() => {
const A = globalThis.FSXAdapter;
const SELF = GetCurrentResourceName();
const now = () => Date.now();
const timers = { setTimeout, clearTimeout };
const native = (name) => (typeof globalThis[name] === 'function' ? globalThis[name] : null);
const emitNet = native('emitNet') || native('TriggerClientEvent');
const onNet = native('onNet');
const execute = native('ExecuteCommand');
const aceAllowed = native('IsPlayerAceAllowed');
// Whether fsx_core's own principal holds an ACE. Server-side IsAceAllowed
// does not test the calling resource's principal, so ask for
// `resource.<this resource>` explicitly (the add_ace lines in fsx.cfg grant
// it); fall back to IsAceAllowed only where the principal native is missing.
const principalAllowed = native('IsPrincipalAceAllowed');
const currentResource = native('GetCurrentResourceName');
const selfAllowed = principalAllowed && currentResource
  ? (object) => principalAllowed(`resource.${currentResource()}`, object)
  : native('IsAceAllowed');
const playerName = native('GetPlayerName');
const registerCommand = native('RegisterCommand');
const crypto = require('node:crypto');
const CHAT_INIT_MS = 2000;
// src -> when its last chat:init was served
const chatInit = new Map();
const NET = Object.freeze({
  request: 'fsx_core:client:request', rpc: 'fsx_core:rpc', reply: 'fsx_core:rpc:reply', ask: 'fsx_core:ask', answer: 'fsx_core:ask:reply',
});

/** The `[adapter]` settings of the current or last link, or null. */
let settings = null;
let principalsOn = false;

function finalSource(value) {
  const n = Number(value);
  return Number.isInteger(n) && n > 0 && n <= 2147483647 ? n : null;
}

function send(src, event, ...args) {
  if (emitNet) emitNet(event, src, ...args);
}

/** The resource calling an export, never fsx_core itself, or null. */
function invoker() {
  const name = GetInvokingResource();
  return typeof name === 'string' && name.length > 0 && name !== SELF ? name : null;
}

const forbidden = () => A.err('FORBIDDEN', 'no identifiable calling resource', 'never');

function online() {
  const list = typeof getPlayers === 'function' ? getPlayers() : [];
  return list.map(finalSource).filter((s) => s !== null);
}

function nameOf(src) {
  const n = playerName ? playerName(String(src)) : null;
  return typeof n === 'string' && n !== '' ? n : `source ${src}`;
}

/** A player's account identifiers for moderation.check (never `ip`). */
function identifiersOf(src) {
  const list = [];
  const n = GetNumPlayerIdentifiers(String(src));
  for (let i = 0; i < n; i++) list.push(GetPlayerIdentifier(String(src), i));
  return FSXGate.identifiers(list);
}

/**
 * moderation.check as fsx_core itself (a resource-level read), with the
 * connection's token digests when it has any.
 */
function check(identifiers, cb, tokens) {
  const input = { identifiers };
  if (Array.isArray(tokens) && tokens.length > 0) input.tokens = tokens;
  return A.callResource(A.self(), 'moderation.check', input, cb);
}

// ------------------------------------------------------------- log sinks

const logs = FSXLogs.create({
  webhook: (category) => GetConvar(`fsx_log_webhook_${category}`, ''),
  post: FSXLogs.httpsPost,
  now,
  timers,
  mark: A.mark,
});

/** Who acted in an audit entry, without identifiers. */
function actorOf(entry) {
  if (entry.actor !== 'character') return `resource ${entry.resource}`;
  const src = A.sourceOf(entry.sessionId);
  const record = src === null ? null : A.player(src);
  const profile = record && record.view && record.view.profile;
  if (!profile) return 'a character no longer online';
  return `${profile.displayName} (character ${profile.characterId}, source ${src})`;
}

// ------------------------------------------------------------- client fields

/** A client field's pushed value: the tracked bag for `inventory`. */
function fieldValue(record, f) {
  if (f === 'inventory' && FSXItems.tracking()) return FSXItems.clientValue(record);
  return record.view && Object.hasOwn(record.view, f) ? record.view[f] : null;
}

const newSync = (fields) => FSXClientSync.create({ fields, send, now, schedule: FSXTurns.soon, value: fieldValue });
let sync = newSync([]);
// A tracked bag was read again: push it to its own player.
FSXItems.onRefreshed((src, record) => sync.changed(src, record, record.rev, ['inventory']));

// ------------------------------------------------------------- RPC

const rpc = FSXRpc.create({
  reply: (src, id, value, error) => send(src, NET.reply, id, value, error),
  now,
  timers,
  mark: A.mark,
});

// Server -> client asks (FSX.rpc.ask); IDs are unique per adapter start.
const askPrefix = crypto.randomBytes(4).toString('hex');
let askCounter = 0;
const asks = FSXRpc.createAsk({
  send: (src, id, owner, name, args) => send(src, NET.ask, id, owner, name, args),
  now,
  timers,
  mark: A.mark,
  newId: () => `${askPrefix}.${++askCounter}`,
});

// ------------------------------------------------------------- suggestions

const suggest = FSXSuggest.create({
  send,
  allowed: (src, ace) => Boolean(aceAllowed && aceAllowed(String(src), ace)),
  players: online,
  schedule: FSXTurns.soon,
});

// Principals moved: refresh that player's suggestions once, next turn.
const moved = new Set();
function refreshSoon(src) {
  if (moved.size === 0) {
    setImmediate(() => {
      const due = [...moved];
      moved.clear();
      for (const s of due) suggest.refresh(s);
    });
  }
  moved.add(src);
}

// ------------------------------------------------------------- principals

const principals = FSXPrincipals.create({
  execute: (command) => { if (execute) execute(command); },
  mark: A.mark,
  changed: refreshSoon,
});

/** Whether principals can be added: on in the settings and allowed. */
function principalsAllowed() {
  if (!settings || !settings.acePrincipals || !execute) return false;
  if (selfAllowed && !(selfAllowed('command.add_principal') && selfAllowed('command.remove_principal'))) {
    A.mark('principals.denied', { reason: 'add_ace resource.fsx_core command.add_principal and command.remove_principal' });
    return false;
  }
  return true;
}

/** The staff roles of a bound player: from its connection's gate, or asked. */
function staffAtBind(src, record) {
  const sessionId = record.sessionId;
  const apply = (roles) => {
    if (A.player(src) !== record || record.sessionId !== sessionId) return;
    principals.staff(src, roles);
    const held = Array.isArray(roles) ? roles.filter((r) => FSXPrincipals.ROLE.test(r)) : [];
    if (held.length > 0) logs.post('staff', 'Staff member joined', [['Player', nameOf(src), true], ['Roles', held.join(', '), true]]);
  };
  const seen = gateway.takeStaff(record.license);
  if (seen) return apply(seen);
  if (!settings.moderationCheck) return undefined;
  const refused = check(identifiersOf(src), (value, error) => {
    if (error) {
      A.mark('principals.staff_failed', { source: src, code: error.code });
      return;
    }
    apply(value && value.staff);
  });
  if (refused) A.mark('principals.staff_failed', { source: src, code: refused.code });
  return undefined;
}

// ------------------------------------------------------------- gate

const policyProblems = [];
let policy = FSXGate.policy((key, fallback) => GetConvar(key, fallback), policyProblems);
for (const problem of policyProblems) A.mark('gate.policy_problem', { problem });

/** One Discord API read of a guild member, answered once on the game thread. */
function discordGet(userId, cb) {
  const https = require('node:https');
  const answer = (status, body) => setImmediate(() => cb(status, body));
  // An invalid guild or no token: never send the token anywhere.
  if (!policy.discord.ready) {
    answer(0, '');
    return;
  }
  const url = `https://discord.com/api/v10/guilds/${policy.discord.guild}/members/${userId}`;
  let req;
  try {
    req = https.request(url, {
      method: 'GET',
      headers: { Authorization: `Bot ${policy.discord.token}`, 'User-Agent': 'fsx_core (gate)' },
      timeout: policy.discord.timeoutMs,
    }, (res) => {
      let text = '';
      res.setEncoding('utf8');
      res.on('data', (chunk) => { if (text.length < 65536) text += chunk; });
      res.on('end', () => answer(res.statusCode || 0, text));
      res.on('error', () => answer(0, ''));
    });
  } catch {
    answer(0, '');
    return;
  }
  req.on('timeout', () => req.destroy(new Error('timeout')));
  req.on('error', () => answer(0, ''));
  req.end();
}

const members = FSXGate.discordMembers({
  get: discordGet, now, timers, timeoutMs: policy.discord.timeoutMs, cacheMs: policy.discord.cacheMs, mark: A.mark,
});

// ------------------------------------------------------------- queue

/** A joined player's license as the adapter keeps it, or null. */
function licenseOfSource(src) {
  const record = A.player(src);
  if (record && record.license) return record.license;
  let found = null;
  const n = GetNumPlayerIdentifiers(String(src));
  for (let i = 0; i < n; i++) {
    const id = GetPlayerIdentifier(String(src), i);
    if (typeof id === 'string' && id.startsWith('license:')) found = id.slice(8).toLowerCase();
  }
  return found;
}

const queuePolicy = FSXQueue.policy((key, fallback) => GetConvar(key, fallback));
const endpointOf = native('GetPlayerEndpoint');
const queue = FSXQueue.create({
  policy: () => queuePolicy,
  maxPlayers: () => {
    const n = Number(GetConvar('sv_maxclients', '48'));
    return Number.isInteger(n) && n > 0 ? n : 48;
  },
  joined: () => online().length,
  // Without the native every waiting player counts as present.
  present: (temp) => !endpointOf || Boolean(endpointOf(String(temp))),
  ace: (temp, ace) => Boolean(aceAllowed && aceAllowed(String(temp), ace)),
  now,
  timers,
  mark: A.mark,
});
if (queuePolicy.on) A.mark('queue', { graceS: queuePolicy.graceMs / 1000, staffPriority: queuePolicy.staffPriority, max: queuePolicy.max });

const gateway = FSXGate.create({
  holding: () => queuePolicy.on,
  hold: (job, release) => queue.hold(job.temp, job.license, job.roles, job.deferrals, release),
  settings: () => settings,
  active: A.active,
  check,
  policy: () => policy,
  ace: (temp, ace) => Boolean(aceAllowed && aceAllowed(String(temp), ace)),
  live: A.live,
  discord: members.member,
  mark: A.mark,
  log: (category, title, fields) => logs.post(category, title, fields),
  timers,
  now,
});

A.mark('gates', {
  duplicate: policy.duplicate,
  allowlist: policy.allowlist.on,
  closed: policy.closed.on,
  discord: policy.discord.on,
  discordFailOpen: policy.discord.failOpen,
});

/** `fsx_close [message]` and `fsx_open`: the console or an ACE holder. */
if (registerCommand) {
  registerCommand('fsx_close', (source, args) => {
    const message = Array.isArray(args) ? args.join(' ') : '';
    policy = FSXGate.withClosed(policy, true, message === '' ? undefined : message);
    A.mark('gate.closed_mode', { closed: true, by: Number(source) || 0 });
    logs.post('staff', 'Server closed for new connections', [['By', Number(source) ? nameOf(source) : 'console', true]]);
  }, true);
  registerCommand('fsx_open', (source) => {
    policy = FSXGate.withClosed(policy, false);
    A.mark('gate.closed_mode', { closed: false, by: Number(source) || 0 });
    logs.post('staff', 'Server open for connections', [['By', Number(source) ? nameOf(source) : 'console', true]]);
  }, true);
}

// ------------------------------------------------------------- txAdmin

const resourceState = native('GetResourceState');
const pedOf = native('GetPlayerPed');
const coordsOf = native('GetEntityCoords');
const headingOf = native('GetEntityHeading');
const healthOf = native('GetEntityHealth');
const armourOf = native('GetPedArmour');
const bucketOf = native('GetPlayerRoutingBucket');
const SAVE_WAIT_MS = 5000;

/** A ready player's session as the server sees its ped, for session.save, or null. */
function sessionInput(src) {
  const ped = pedOf ? pedOf(String(src)) : 0;
  if (!ped) return null;
  const input = {};
  const c = coordsOf ? coordsOf(ped) : null;
  const wire = globalThis.FSXLink.positionToWire;
  const [x, y, z] = Array.isArray(c) ? c : c && typeof c === 'object' ? [c.x, c.y, c.z] : [];
  const heading = wire(((Number(headingOf ? headingOf(ped) : 0) % 360) + 360) % 360);
  const pos = [x, y, z].map((v) => wire(v));
  if (pos.every((v) => v !== null) && heading !== null && !(x === 0 && y === 0 && z === 0)) {
    input.position = { x: pos[0], y: pos[1], z: pos[2], heading };
  }
  const int = (v, max) => (Number.isFinite(Number(v)) ? Math.min(max, Math.max(0, Math.round(Number(v)))) : null);
  const health = healthOf ? int(healthOf(ped), 1000) : null;
  const armour = armourOf ? int(armourOf(ped), 1000) : null;
  const bucket = bucketOf ? Number(bucketOf(String(src))) : NaN;
  if (health !== null) input.health = health;
  if (armour !== null) input.armour = armour;
  if (Number.isInteger(bucket) && bucket >= 0) input.bucket = bucket;
  return Object.keys(input).length > 0 ? input : null;
}

/** Save every ready session as fsx_core (session.write); `cb(saved, failed)` once. */
function saveSessions(cb) {
  const who = A.self();
  let left = 0;
  let saved = 0;
  let failed = 0;
  let finished = false;
  const finish = () => {
    if (finished) return;
    finished = true;
    cb(saved, failed);
  };
  const settle = (ok) => {
    if (ok) saved++;
    else failed++;
    left--;
    if (left === 0) finish();
  };
  for (const src of online()) {
    const record = A.player(src);
    const input = record && record.state === 'ready' && record.sessionId ? sessionInput(src) : null;
    if (!input) continue;
    left++;
    const refused = A.callAs(who, 'session.save', A.handleOf(record), input, null, (v, e) => {
      if (e) A.mark('txadmin.save_failed', { source: src, code: e.code });
      settle(!e);
    });
    if (refused) {
      A.mark('txadmin.save_failed', { source: src, code: refused.code });
      settle(false);
    }
  }
  if (left === 0) finish();
  else timers.setTimeout(finish, SAVE_WAIT_MS);
}

const txadmin = FSXTxAdmin.create({
  // Through the presentation resource, when it has a `toast` export.
  toast: (src, t) => {
    const name = GetConvar('fsx_presentation', 'fsx_text');
    if (!resourceState || !/^[A-Za-z0-9_-]{1,64}$/.test(name) || resourceState(name) !== 'started') return false;
    try {
      return globalThis.exports[name].toast(src, t) === true;
    } catch {
      return false;
    }
  },
  players: online,
  close: (text) => { policy = FSXGate.withClosed(policy, true, text); },
  save: saveSessions,
  emit: A.emit,
  log: (category, title, fields) => logs.post(category, title, fields),
  mark: A.mark,
});

on('txAdmin:events:announcement', (data) => txadmin.announcement(data));
on('txAdmin:events:scheduledRestart', (data) => txadmin.scheduledRestart(data));
on('txAdmin:events:serverShuttingDown', (data) => txadmin.serverShuttingDown(data));

// ------------------------------------------------------------- observers

A.observe({
  // `adapter` settings always; `audit` frames only with a log sink.
  get accepts() {
    return logs.enabled() ? ['adapter', 'audit'] : ['adapter'];
  },
  linked(s) {
    const before = settings;
    settings = s;
    const fields = s ? s.clientFields : [];
    FSXItems.track(fields.includes('inventory'));
    if (!before || before.clientFields.join() !== fields.join()) sync = newSync(fields);
    const wasOn = principalsOn;
    principalsOn = principalsAllowed();
    if (wasOn && !principalsOn) principals.clearAll();
    // Register fsx_core now, so the first connection does not wait for it.
    if (s && s.moderationCheck && (s.banCheck || principalsOn)) A.self();
    A.mark('extensions', {
      clientFields: fields,
      principals: principalsOn,
      gate: Boolean(s && s.banCheck),
      failOpen: Boolean(s && s.banCheckFailOpen),
      logs: FSXLogs.CATEGORIES.filter((c) => logs.enabled(c)),
    });
    gateway.linked();
  },
  connecting(temp, info) {
    gateway.connecting(temp, info, (() => {
      const list = [];
      const n = GetNumPlayerIdentifiers(String(temp));
      for (let i = 0; i < n; i++) list.push(GetPlayerIdentifier(String(temp), i));
      return list;
    })());
  },
  bound(src, record) {
    if (principalsOn) staffAtBind(src, record);
  },
  loaded(src, record) {
    if (principalsOn) principals.view(src, record.view);
    sync.loaded(src, record);
  },
  changed(src, record, rev, fields) {
    if (principalsOn && (fields.includes('groups') || fields.includes('job'))) principals.view(src, record.view);
    // A tracked bag is pushed once it has been read again.
    sync.changed(src, record, rev, FSXItems.tracking() ? fields.filter((f) => f !== 'inventory') : fields);
  },
  resynced(src, record) {
    if (principalsOn) principals.view(src, record.view);
    sync.loaded(src, record);
  },
  closed(src, record, reason) {
    if (reason === 'logout') principals.logout(src);
    else principals.clear(src);
    sync.cleared(src, reason);
  },
  audit(entry) {
    logs.audit(entry, actorOf(entry));
  },
  // Players dropped after an anti-cheat ban.
  banned(accountRef, sources) {
    logs.post('moderation', 'Players dropped after an anti-cheat ban', [
      ['Players', sources.length > 0 ? sources.map(nameOf).join(', ') : 'none online', true],
    ]);
  },
});

// ------------------------------------------------------------- FXServer

if (onNet) {
  onNet(NET.request, () => {
    const src = finalSource(global.source);
    if (src !== null) sync.request(src, (s) => A.player(s));
  });
  onNet(NET.rpc, (id, name, args, timeoutMs) => {
    const src = finalSource(global.source);
    if (src !== null) rpc.request(src, id, name, args, timeoutMs);
  });
  // Only an answer from the asked player to an open ask counts.
  onNet(NET.answer, (id, value, error) => {
    const src = finalSource(global.source);
    if (src !== null) asks.reply(src, id, value, error);
  });
  // The chat resource's client is ready: send this player's suggestions,
  // at most once per CHAT_INIT_MS, since any client can send the event.
  onNet('chat:init', () => {
    const src = finalSource(global.source);
    if (src === null || now() - (chatInit.get(src) || 0) < CHAT_INIT_MS) return;
    chatInit.set(src, now());
    suggest.forget(src);
    suggest.refresh(src);
  });
}

on('playerJoining', () => {
  const src = finalSource(global.source);
  const license = src === null ? null : licenseOfSource(src);
  if (license) queue.joined(license);
});

on('playerDropped', () => {
  const src = finalSource(global.source);
  if (src === null) return;
  queue.dropped(licenseOfSource(src));
  principals.clear(src);
  rpc.dropPlayer(src);
  asks.dropPlayer(src);
  sync.forget(src);
  suggest.forget(src);
  chatInit.delete(src);
});

on('onResourceStart', (name) => {
  // A restarted chat forgets every suggestion; each client sends chat:init.
  if (name === 'chat') for (const src of online()) suggest.forget(src);
});

on('onResourceStop', (name) => {
  if (name === SELF) {
    principals.clearAll();
    return;
  }
  rpc.dropResource(name);
  asks.dropResource(name);
  suggest.dropResource(name);
  logs.forget(name);
});

const api = {
  /**
   * Register an RPC for the calling resource: `handler(source, args,
   * respond)`, `respond(value)` or `respond(null, { code, message })`.
   * Returns null or an error.
   */
  fsxRpcRegister(name, handler) {
    const owner = invoker();
    return owner ? rpc.register(owner, name, handler) : forbidden();
  },
  /** Remove the calling resource's RPC. Idempotent. */
  fsxRpcUnregister(name) {
    const owner = invoker();
    return owner ? rpc.unregister(owner, name) : false;
  },
  /**
   * Ask player `source`'s client SDK of the calling resource for `name`
   * (`FSX.rpc.handle`): `cb(value, err)` once. Returns null or an error.
   */
  fsxRpcAsk(source, name, args, timeoutMs, cb) {
    const owner = invoker();
    if (!owner) return forbidden();
    const src = finalSource(source);
    if (src === null || !A.player(src)) return A.err('INVALID_ARGUMENT', 'source must be a connected player', 'fix');
    return asks.ask(owner, src, name, args, timeoutMs, cb);
  },
  /** Post `fields` to log category `category`: `[queued, err]`. */
  fsxLog(category, fields) {
    const owner = invoker();
    return owner ? logs.script(owner, category, fields) : [false, forbidden()];
  },
  /** Suggest the calling resource's command (or alias, `aliasOf`) to players passing `ace`. */
  fsxSuggest(name, help, params, ace, aliasOf) {
    const owner = invoker();
    return owner ? suggest.add(owner, name, help, params, ace, aliasOf) : forbidden();
  },
  /** Every SDK command of every resource, for help menus. */
  fsxCommands() {
    return invoker() ? suggest.list() : null;
  },
  /** Withdraw the calling resource's suggestion. Idempotent. */
  fsxUnsuggest(name) {
    const owner = invoker();
    return owner ? suggest.remove(owner, name) : false;
  },
};

for (const [name, fn] of Object.entries(api)) exports(name, fn);

// server/platform.js logs game-event drops through the script-log path.
globalThis.FSXExtensions = Object.freeze({
  scriptLog: (category, fields) => logs.script(SELF, category, fields),
  nameOf,
});
})();
