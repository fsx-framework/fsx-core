// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * Quick calls (`[adapter] quick_calls`): the adapter answers a
 * simple change from the player's live copy, inside the call, and hands
 * the same change to the core right after.
 *
 * - Only a change `server/quick_rules.js` is certain of, by the actor for
 *   itself, under an operation ID this adapter minted and nobody used yet.
 *   Everything else takes the normal way.
 * - Changes go to the core in the order they were answered, before any
 *   request sent later, and stay in the journal until the core answered.
 *   The core never turns one away while it runs. After a lost link they are
 *   sent again; the operation ID makes a repeat harmless. A journal left at
 *   a stop is kept in a file and sent at the next start.
 * - While a normal durable call that names a character is under way, no
 *   change of that character is quick.
 * - Until the core has answered, the player's view shows its last revision
 *   plus the open changes, and `player.changed` waits for the answer.
 *
 * Loads after server/items.js. Scripts of one resource share a global
 * scope, so everything here stays inside one function scope (left
 * unindented).
 */
(() => {
const A = globalThis.FSXAdapter;
const R = globalThis.FSXQuickRules;
const W = globalThis.FSXWire;
const { INPUTS, pick, decimal, storedValue } = globalThis.FSXGameplay;
const SELF = GetCurrentResourceName();
const { randomBytes } = require('node:crypto');
/** A timer that does not wait for the resource's turn. */
const setNodeTimeout = require('node:timers').setTimeout;
const FILE = '.quick-calls.json';

/** Changes the core has not answered yet, over all players. */
const MAX_OPEN = 512;
const MAX_MINTED = 8192;
const BUDGET_MS = 5000;
const RETRY_MS = 250;
const SEND_MS = 2;
const AWAKE_MS = 5000;
/** A budget answer is asked for again after this long, and one that is too low at most this often. */
const LEFT_FRESH_MS = 600000;
const LEFT_EVERY_MS = 5000;
/** How long a character waits after a normal call whose outcome is unknown. */
const UNKNOWN_MS = 5000;
const TRANSIENT = new Set(['UNAVAILABLE', 'OVERLOADED', 'DEADLINE_EXCEEDED', 'OUTCOME_UNKNOWN']);
/** The methods `fsxQuickNow` answers. */
const NOW = new Set(['money.pay', 'money.charge', 'data.set']);
const OVERLAID = ['balance', 'accounts', 'inventory'];

/** The core's settings for quick calls, or null while they are off. */
let cfg = null;
/** Open changes in the order they were answered. */
let journal = [];
let unsent = 0;
/** The core turned a change away: the others come back before any is sent again. */
let turned = false;
let awake = false;
let lastCall = 0;
let waker = null;
let retry = null;
let kept = false;
/** operation ID -> player record it was minted for, until its first use. */
const minted = new Map();
/** Block of IDs a script makes itself -> `{ name, high }`: its resource and the highest one used. */
const blocks = new Map();
const MAX_BLOCKS = 1024;
/**
 * What every call of a script would find out again, by the key only that
 * script has: `{ name, entry, block, b, may, people }`, `may` the methods it
 * was answered before and `people` its players by session. Whatever ends one
 * of these takes it out.
 */
const lanes = new Map();
const BLOCK = 56;
/** character ID -> normal durable calls under way that name it. */
const busy = new Map();
/** player record -> its open changes and what the core last said. */
const players = new Map();
/**
 * `resource\0item` -> what is left of its hourly budget. An old answer may be
 * too low, never too high: what the script gave since is taken off, and what
 * it gave before only runs out.
 */
const budgets = new Map();
/** Resource -> what it gave of each item since its whole budget was asked for. */
const asked = new Map();
/** `resource\0item` -> normal grants the core has not answered. */
const granting = new Map();
/** Character or resource name -> its bucket of the core's rate. */
const buckets = new Map();
const MAX_BUCKETS = 2048;

// ------------------------------------------------------------- the view

function stateOf(record) {
  let s = players.get(record);
  if (!s) {
    s = { open: 0, bagOpen: 0, truth: null, change: {}, held: null, src: null, data: new Map() };
    players.set(record, s);
  }
  return s;
}

const shift = (text, by) => (by ? String(Number(text) + by) : text);

/** Show the values `from` with `change` per account kind added. */
function overlay(record, s, from, change) {
  const next = { ...record.view };
  if (from.accounts) {
    const accounts = {};
    for (const [kind, text] of Object.entries(from.accounts)) accounts[kind] = shift(text, change[kind]);
    next.accounts = Object.freeze(accounts);
  }
  if (from.balance !== undefined) next.balance = shift(from.balance, change[cfg ? cfg.defaultKind : '']);
  if (from.inventory !== undefined) {
    const bag = s.bagOpen > 0 ? globalThis.FSXItems.bag(record) : null;
    const mass = bag ? globalThis.FSXItems.massOf(bag) : null;
    next.inventory = mass === null ? from.inventory : Object.freeze({
      slotsUsed: bag.items.length, slotLimit: bag.slotLimit, mass, massLimit: bag.massLimitG,
    });
  }
  record.view = Object.freeze(next);
}

function opened(record, s) {
  if (s.open === 0) {
    s.truth = {};
    for (const f of OVERLAID) if (Object.hasOwn(record.view, f)) s.truth[f] = record.view[f];
  }
  s.open++;
}

/**
 * The core changed `fields` of the record's view. True while the record has
 * open changes: the notice then waits for the core's next answer.
 */
function hold(src, record, fields) {
  A.now();
  const s = players.get(record);
  if (!s || s.open === 0) return false;
  if (record.repair) {
    players.delete(record);
    return false;
  }
  for (const f of OVERLAID) if (fields.includes(f)) s.truth[f] = record.view[f];
  const shown = { ...record.view };
  for (const f of OVERLAID) if (s.shown && Object.hasOwn(s.shown, f)) shown[f] = s.shown[f];
  record.view = Object.freeze(shown);
  s.src = src;
  s.held = new Set([...(s.held || []), ...fields]);
  return true;
}

/** The core answered `e`, committed or not. */
function settle(e, committed, version) {
  const { record } = e;
  const { state: s } = e;
  if (!s) return;
  if (record.repair) players.delete(record); // its snapshot is the core's word
  if (players.get(record) !== s) {
    if (e.bagVersion && !committed && record.view) globalThis.FSXItems.touch(record);
    return;
  }
  s.open--;
  for (const [kind, by] of Object.entries(e.money || {})) s.change[kind] -= by;
  let bagKnown = true;
  if (e.bagVersion) {
    s.bagOpen--;
    bagKnown = committed && version === e.bagVersion;
    if (!bagKnown) globalThis.FSXItems.touch(record);
  }
  if (e.method === 'data.set' && !committed) s.data.delete(e.resource);
  if (!record.view) return;
  overlay(record, s, s.truth, s.change);
  s.shown = record.view;
  const { held } = s;
  s.held = null;
  if (s.open === 0) {
    s.truth = null;
    s.shown = null;
  }
  if (!committed) A.viewChanged(s.src, record, [...new Set([...(held || []), ...OVERLAID.filter((f) => Object.hasOwn(record.view, f))])]);
  else if (held && s.src !== null) A.viewChanged(s.src, record, [...held], e.bagVersion !== undefined && bagKnown);
  if (e.bagVersion && bagKnown && s.bagOpen === 0) globalThis.FSXItems.refreshed(record);
}

// ------------------------------------------------------------- the journal

function wake() {
  lastCall = performance.now();
  if (awake) return;
  awake = true;
  if (!waker) waker = setNodeTimeout(tick, SEND_MS);
  else waker.refresh();
}

/**
 * Hands over what is open every SEND_MS while changes come in, and sleeps
 * AWAKE_MS after the last one, so that no change needs a timer of its own.
 */
function tick() {
  A.now();
  if (unsent > 0 && !retry) flush(); // `later` waits longer between two tries
  if (unsent === 0 && performance.now() - lastCall > AWAKE_MS) {
    awake = false;
    return;
  }
  if (!waker) waker = setNodeTimeout(tick, SEND_MS);
  else waker.refresh();
}

function sendOne(e) {
  const payload = { resource: e.resource, characterId: e.characterId, method: e.method, input: e.input, operationId: e.operationId };
  if (e.sessionId) payload.sessionId = e.sessionId;
  return A.request('decided', payload, { untilClosed: true, mutation: true }, (r) => answered(e, r));
}

/** Send every open change that is not under way. Whether none is left. */
function flush() {
  A.now();
  if (unsent === 0) return true;
  if (turned && unsent < journal.length) return false; // `answered` goes on
  turned = false;
  const refused = [];
  A.together(() => {
    for (const e of journal) {
      if (e.sent) continue;
      const error = sendOne(e);
      if (error && TRANSIENT.has(error.code)) break; // it stays first in line
      if (error) refused.push([e, error]);
      e.sent = true;
      unsent--;
    }
  });
  // Scripts hear of it, which needs the resource's turn.
  if (refused.length > 0) FSXTurns.soon(() => { for (const [e, error] of refused) answered(e, { error }); });
  if (unsent > 0) later();
  return unsent === 0;
}

function later() {
  if (retry) return;
  retry = setTimeout(() => {
    retry = null;
    flush();
  }, RETRY_MS);
}

function answered(e, r) {
  A.now();
  const place = journal.indexOf(e);
  if (place < 0) return;
  if (r.error && TRANSIENT.has(r.error.code)) {
    e.sent = false;
    unsent++;
    turned = true;
    later();
    return;
  }
  journal.splice(place, 1);
  const committed = !r.error && r.value.status === 'committed';
  if (!committed) {
    A.mark('quick.refused', { method: e.method, resource: e.resource, reason: r.error ? r.error.code : String(r.value.reason) });
  }
  settle(e, committed, committed && r.value.result ? r.value.result.version : null);
  if (kept && journal.length === 0) keep();
}

/** Write the journal to its file, or empty the file. */
function keep() {
  const open = journal.map(({ resource, characterId, method, input, operationId }) => ({ resource, characterId, method, input, operationId }));
  kept = open.length > 0;
  SaveResourceFile(SELF, FILE, JSON.stringify(open), -1);
}

/** Changes a stop left behind, sent once the link is up. */
function recall() {
  const text = LoadResourceFile(SELF, FILE);
  if (!text) return;
  let open;
  try {
    open = JSON.parse(text);
  } catch {
    A.mark('quick.journal_unreadable', {});
    return;
  }
  if (!Array.isArray(open) || open.length === 0) return;
  journal = open.map((e) => ({ ...e, record: null, sent: false }));
  unsent = journal.length;
  kept = true;
  A.mark('quick.journal_resumed', { changes: unsent });
}

// ------------------------------------------------------------- budgets

function ask(key, resource, itemId, characterId) {
  // The core must have seen every grant this side counted.
  if (granting.has(key) || !flush()) return;
  const b = budgets.get(key) || { left: 0 };
  const refused = A.request('decided', { resource, characterId, method: 'inventory.left', input: { itemId } }, { budgetMs: BUDGET_MS }, (r) => {
    if (budgets.get(key) !== b) return;
    b.asking = false;
    if (!r.error && Number.isInteger(r.value.left)) b.left = r.value.left - b.since;
  });
  if (refused) return;
  Object.assign(b, { at: performance.now(), since: 0, asking: true });
  budgets.set(key, b);
}

/**
 * What is left of every hourly budget of `resource`, asked for as soon as it
 * is registered: the first grant of an item is then as quick as the next.
 */
function askAll(resource, after, since) {
  if (after === undefined && !flush()) return;
  const at = performance.now();
  const input = after === undefined ? {} : { after };
  const refused = A.request('decided', { resource, method: 'inventory.left', input }, { budgetMs: BUDGET_MS }, (r) => {
    if (asked.get(resource) !== since) return;
    if (r.error || r.value.left === null || typeof r.value.left !== 'object') {
      asked.delete(resource);
      return;
    }
    for (const [itemId, left] of Object.entries(r.value.left)) {
      const key = `${resource}\0${itemId}`;
      if (!budgets.has(key) && !granting.has(key) && Number.isInteger(left)) budgets.set(key, { left: left - (since.get(itemId) || 0), at, since: 0, asking: false });
    }
    if (typeof r.value.next === 'string') askAll(resource, r.value.next, since);
    else asked.delete(resource);
  });
  if (refused) asked.delete(resource);
  else asked.set(resource, since);
}

/** Units of its hourly budget `resource` may still grant, as far as known. */
function leftOf(resource, itemId, quantity, characterId) {
  const key = `${resource}\0${itemId}`;
  const b = budgets.get(key);
  const age = b ? performance.now() - b.at : Infinity;
  if (age > LEFT_FRESH_MS || (!b.asking && b.left < quantity && age > LEFT_EVERY_MS)) ask(key, resource, itemId, characterId);
  return b ? b.left : 0;
}

function spend(resource, itemId, quantity) {
  const since = asked.get(resource);
  if (since) since.set(itemId, (since.get(itemId) || 0) + quantity);
  const b = budgets.get(`${resource}\0${itemId}`);
  if (!b) return;
  b.left -= quantity;
  b.since += quantity;
}

// ------------------------------------------------------------- deciding

function bucket(name, rate, now) {
  let b = buckets.get(name);
  if (!b) {
    if (buckets.size >= MAX_BUCKETS) {
      for (const [k, old] of buckets) if (now - old.at > 1000 * (old.burst / old.perSecond)) buckets.delete(k);
    }
    b = { tokens: rate.burst, at: now, burst: rate.burst, perSecond: rate.perSecond };
    buckets.set(name, b);
  }
  b.tokens = Math.min(b.burst, b.tokens + ((now - b.at) / 1000) * b.perSecond);
  b.at = now;
  return b;
}

/**
 * Take one change from the player's and the resource's rate, as the core
 * counts it. `must`: a normal call, whose rate the core checks itself.
 */
function pay(characterId, resource, must) {
  const now = performance.now();
  const its = bucket(resource, cfg.resource, now);
  const own = characterId ? bucket(characterId, cfg, now) : null;
  if (!must && (its.tokens < 1 || (own && own.tokens < 1))) return false;
  its.tokens = Math.max(0, its.tokens - 1);
  if (own) own.tokens = Math.max(0, own.tokens - 1);
  return true;
}

/** The block of an ID a script made and its number there, or null. */
function blockOf(operationId) {
  if (operationId.length !== BLOCK + 12) return null;
  const b = blocks.get(operationId.slice(0, BLOCK));
  if (!b) return null;
  let n = 0;
  for (let i = BLOCK; i < operationId.length; i++) {
    const c = operationId.charCodeAt(i);
    const digit = c >= 48 && c <= 57 ? c - 48 : c >= 97 && c <= 102 ? c - 87 : -1;
    if (digit < 0) return null;
    n = n * 16 + digit;
  }
  return { b, n };
}

/** Whether nobody used `operationId`, as far as this adapter can tell. */
function unused(operationId, record, name) {
  const at = blockOf(operationId);
  if (at === null) return minted.get(operationId) === record;
  return at.b.name === name && at.n > at.b.high;
}

function used(operationId) {
  if (minted.delete(operationId)) return;
  const at = blockOf(operationId);
  if (at && at.n > at.b.high) at.b.high = at.n;
}

function encodable(input) {
  try {
    W.checkOutbound({ input });
    return true;
  } catch {
    return false;
  }
}

function decide(method, input, who, record, s, me, operationId) {
  if (method.startsWith('money.')) return R.money(method, input, me, record.view, cfg);
  if (method === 'data.set') return R.data(input, s.data.get(who.name), encodable);
  const bag = globalThis.FSXItems.bag(record);
  if (!bag || (input.metadata !== undefined && !encodable(input))) return null;
  if (method === 'inventory.take') return R.take(input, me, bag);
  if (method === 'inventory.setMetadata') return R.setMetadata(input, me, bag);
  const def = globalThis.FSXItems.definition(input.itemId);
  if (!def) return null;
  if (method === 'inventory.takeItem') return R.takeItem(input, me, bag, def);
  const mass = globalThis.FSXItems.massOf(bag);
  const left = leftOf(who.name, def.id, input.quantity, me);
  if (def.unique) return R.grantUnique(input, me, bag, def, mass, left, (n) => R.numbers(me, who.name, operationId, n));
  return R.grant(input, me, bag, def, mass, left);
}

function clean(method, input, plain) {
  const out = plain ? input : pick(input, INPUTS[method]);
  if (method === 'data.set') {
    out.value = storedValue(input);
  } else if (Array.isArray(out.metadata) && out.metadata.length === 0) {
    out.metadata = {}; // an empty Lua table
  }
  if (out.expectedVersion !== undefined) out.expectedVersion = decimal(out.expectedVersion);
  return out;
}

/**
 * The receipt of a change answered now, or null for the normal way. `plain`:
 * the input is a new table with only its own fields.
 */
function quick(method, handle, input, operationId, plain) {
  A.now();
  const who = A.consumer();
  if (who.error || !A.steady() || journal.length >= MAX_OPEN) return null;
  const { entry } = who;
  if (!entry.registered || entry.denied || !entry.decides.includes(method)) return null;
  const at = A.current(handle);
  const record = at && at.record;
  if (!record || record.state !== 'ready' || record.repair) return null;
  const { view } = record;
  if (!view || typeof operationId !== 'string' || !unused(operationId, record, who.name)) return null;
  const me = view.profile && view.profile.characterId;
  if (typeof me !== 'string' || busy.has(me)) return null;
  const wanted = clean(method, input, plain);
  if (wanted.characterId !== undefined && wanted.characterId !== me) return null;
  const s = stateOf(record);
  const d = decide(method, wanted, who, record, s, me, operationId);
  if (!d || !pay(me, who.name, false)) return null;
  const e = { record, state: s, sent: false, resource: who.name, characterId: me, sessionId: record.sessionId, method, input: wanted, operationId };
  remember(who.name, operationId, method, { record, src: at.src, me, s });
  if (d.bag) {
    enter(e, at.src, d);
  } else {
    // The script has its answer first. Whoever reads the view, and every
    // way into this file, does the rest before.
    if (d.money) A.outdated(record);
    A.later(() => enter(e, at.src, d));
  }
  wake();
  return { operationId, status: 'committed', result: d.result };
}

/** The next call of this script for this player finds all this ready. */
function remember(name, operationId, method, person) {
  const b = blocks.get(operationId.slice(0, BLOCK));
  const lane = b && b.name === name ? lanes.get(b.key) : null;
  if (!lane || !NOW.has(method)) return;
  lane.may.add(method);
  lane.people.set(person.record.sessionId, person);
}

/** `fsxQuickNow`: what the answer lacks, null, or 0 when nothing is ready. */
function quickNow(key, method, sessionId, n, a, b, c) {
  const lane = lanes.get(key);
  const person = lane && lane.people.get(sessionId);
  if (!person || !lane.may.has(method)) return 0;
  A.now();
  const { record, me, s } = person;
  if (!A.steady() || journal.length >= MAX_OPEN || !lane.entry.registered || lane.entry.denied) return null;
  if (record.state !== 'ready' || record.repair || busy.has(me)) return null;
  if (players.get(record) !== s) return 0;
  if (!Number.isSafeInteger(n) || n <= lane.b.high) return null;
  let by = 0;
  let d = null;
  if (method === 'data.set') {
    if (!R.small(b)) return 0;
    d = R.next(a, c, s.data.get(lane.name));
    if (!d) return null;
  } else {
    by = R.change(method === 'money.pay' ? 1 : -1, a, b, c, record.view, cfg);
    if (by === 0) return null;
  }
  if (!pay(me, lane.name, false)) return null;
  lane.b.high = n;
  if (by !== 0) A.outdated(record);
  A.later(() => {
    if (lane.scratch) return;
    const input = by !== 0 ? { kind: a, amount: b, reason: c } : { key: a, value: b, expectedVersion: decimal(c) };
    const operationId = lane.block + n.toString(16).padStart(12, '0');
    const e = { record, state: s, sent: false, resource: lane.name, characterId: me, sessionId, method, input, operationId };
    enter(e, person.src, d || { money: { [a]: by } });
  });
  wake();
  return d ? d.result.version : true;
}

const WARM_STEPS = 20;
const WARM_CALLS = 100;
const WARM_EVERY_MS = 10;
let warmed = false;

/**
 * Answer some calls for nobody after the start: the JavaScript engine
 * compiles only code it has seen often. The player, the script and what they
 * change exist only here.
 */
function warmUp() {
  warmed = true;
  const kind = cfg.defaultKind;
  const lane = {
    name: '\0warm', entry: { registered: true, denied: null }, block: '', b: { name: '\0warm', high: 0, key: '\0warm' },
    may: new Set(NOW), people: new Map(), scratch: true,
  };
  const names = [lane.name, '\0nobody'];
  let step = 0;
  let n = 0;
  let answers = 0;
  const run = () => {
    if (step++ >= WARM_STEPS || !cfg || !A.steady()) {
      A.mark('quick.warm', { answers });
      return;
    }
    const record = A.scratch({ profile: null, accounts: { [kind]: '1000' }, balance: '1000' });
    const s = stateOf(record);
    lane.people.set('', { record, src: 0, me: names[1], s });
    lanes.set(lane.name, lane);
    for (const name of names) buckets.set(name, { tokens: 1e6, at: performance.now(), burst: 1e6, perSecond: 1 });
    s.data.set(lane.name, { last: 1, keys: new Map([['key', 1]]) });
    for (let i = 0; i < WARM_CALLS; i++) {
      const value = i % 3 === 2;
      const answer = quickNow(lane.name, value ? 'data.set' : i % 3 ? 'money.charge' : 'money.pay', '', ++n, value ? 'key' : kind, value ? { n: i } : '5', value ? '1' : 'warm');
      if (answer) answers++;
    }
    A.now();
    lanes.delete(lane.name);
    players.delete(record);
    for (const name of names) buckets.delete(name);
    setNodeTimeout(run, WARM_EVERY_MS);
  };
  setNodeTimeout(run, WARM_EVERY_MS);
}

/** Show the answered change `e`, decided as `d`, and put it into the journal. */
function enter(e, src, d) {
  const { record, state: s } = e;
  used(e.operationId);
  opened(record, s);
  s.src = src;
  if (d.money) {
    e.money = d.money;
    for (const kind of Object.keys(d.money)) s.change[kind] = (s.change[kind] || 0) + d.money[kind];
  }
  if (d.bag) {
    e.bagVersion = d.bag.version;
    s.bagOpen++;
    globalThis.FSXItems.put(record, d.bag);
    if (e.method === 'inventory.grant') spend(e.resource, e.input.itemId, e.input.quantity);
  }
  if (d.version) {
    const known = s.data.get(e.resource);
    known.last = d.version;
    known.keys.set(e.input.key, d.version);
  }
  // On top of what is shown now: the core may have sent the values after an
  // earlier change already and not its answer.
  if (d.money || d.bag) overlay(record, s, record.view, d.money || {});
  s.shown = record.view;
  journal.push(e);
  unsent++;
}

// ------------------------------------------------------------- normal calls

/** Every ready character a normal call names, its actor included. */
function named(input, record) {
  const ids = new Set();
  if (record && record.view && record.view.profile) ids.add(record.view.profile.characterId);
  const look = (v, depth) => {
    if (typeof v === 'string') {
      if (A.ids.character(v)) ids.add(v);
    } else if (v !== null && typeof v === 'object' && depth < 2) {
      for (const x of Object.values(v)) look(x, depth + 1);
    }
  };
  look(input, 0);
  return ids;
}

/** A normal durable call is sent: `done(error)` once it is answered. */
function normal(who, method, input, operationId, record) {
  A.now();
  if (!cfg || typeof operationId !== 'string') return () => {};
  // An ID `operation.resolve` asks about is settled from then on: the core
  // cancels one it has not seen.
  if (method !== 'operation.get') used(operationId);
  if (method.startsWith('operation.')) return () => {};
  pay(record && record.view && record.view.profile ? record.view.profile.characterId : null, who.name, true);
  const grant = /grant/i.test(method) && input && typeof input.itemId === 'string' ? `${who.name}\0${input.itemId}` : null;
  if (grant) {
    spend(who.name, input.itemId, Number(input.quantity) || 0);
    granting.set(grant, (granting.get(grant) || 0) + 1);
  }
  const ids = named(method === 'data.set' ? { characterId: input.characterId } : input, record);
  for (const id of ids) busy.set(id, (busy.get(id) || 0) + 1);
  const less = (map, key) => {
    const n = (map.get(key) || 0) - 1;
    if (n > 0) map.set(key, n);
    else map.delete(key);
  };
  const free = () => {
    for (const id of ids) less(busy, id);
    if (grant) less(granting, grant);
  };
  return (error) => {
    if (error && error.code === 'OUTCOME_UNKNOWN') setTimeout(free, UNKNOWN_MS);
    else free();
  };
}

/**
 * A committed write of a character's value: each one takes the next version
 * of its namespace, a removal has version 0. So the versions of the keys
 * written while the player is here are known.
 */
function learn(e) {
  A.now();
  const record = cfg && typeof e.characterId === 'string' ? A.ids.character(e.characterId) : null;
  if (!record) return;
  const { data } = stateOf(record);
  const n = Number(e.version);
  const known = data.get(e.namespace);
  if (n === 0) {
    if (known) known.keys.delete(e.key);
  } else if (!Number.isSafeInteger(n)) {
    data.delete(e.namespace);
  } else if (!known) {
    data.set(e.namespace, { last: n, keys: new Map([[e.key, n]]) });
  } else if (n > known.last) {
    known.last = n;
    known.keys.set(e.key, n);
  }
}

function forgetPlayer(src, record) {
  A.now();
  players.delete(record);
  ended(record.sessionId);
}

/** The session, or every one, is no longer what it was. */
function ended(sessionId) {
  A.now();
  if (sessionId === undefined) lanes.clear();
  else for (const lane of lanes.values()) lane.people.delete(sessionId);
}

A.observe({
  linked(adapter) {
    A.now();
    cfg = adapter && adapter.quick ? adapter.quick : null;
    budgets.clear();
    asked.clear();
    buckets.clear();
    minted.clear();
    blocks.clear();
    lanes.clear();
    if (cfg && !warmed) warmUp();
    wake();
  },
  closed: forgetPlayer,
  resynced: forgetPlayer,
  data: learn,
});

A.quick({
  hold,
  flush,
  normal,
  /** A script may give or take items: read what that takes before it does. */
  registered(name, entry) {
    if (!cfg || !entry.decides.some((method) => method.startsWith('inventory.'))) return;
    globalThis.FSXItems.prepare();
    if (entry.decides.includes('inventory.grant')) askAll(name, undefined, new Map());
  },
  stop() {
    flush();
    if (journal.length > 0) keep();
  },
  ended,
  stopped(name) {
    A.now();
    for (const [key, lane] of lanes) if (lane.name === name) lanes.delete(key);
  },
  /** Take the block for `who`; its key for `fsxQuickNow`. */
  block(block, who) {
    if (!cfg) return null;
    if (blocks.size >= MAX_BLOCKS) {
      const [first, old] = blocks.entries().next().value;
      blocks.delete(first);
      lanes.delete(old.key);
    }
    const key = randomBytes(16).toString('hex');
    const b = { name: who.name, high: 0, key };
    blocks.set(block, b);
    lanes.set(key, { name: who.name, entry: who.entry, block, b, may: new Set(), people: new Map(), scratch: false });
    return key;
  },
  mint(operationId, record) {
    if (!cfg) return;
    if (minted.size >= MAX_MINTED) minted.delete(minted.keys().next().value);
    minted.set(operationId, record);
  },
});

/**
 * A durable call answered inside the call: its receipt as JSON; null when it
 * has to take the normal way, or false while quick calls are off.
 */
exports('fsxQuick', (method, handle, input, operationId) => {
  if (!cfg) return false;
  const receipt = quick(String(method), handle, input, operationId);
  return receipt && JSON.stringify(receipt);
});

/**
 * `fsxQuickFlat` for a script's newest operation ID, the `n`th of its block,
 * and a player it was answered for before: `key` stands for the caller.
 * 0: `fsxQuickFlat` has to answer.
 */
exports('fsxQuickNow', (key, method, sessionId, n, a, b, c) => (cfg ? quickNow(key, method, sessionId, n, a, b, c) : false));

/** The fields the SDK sends as plain arguments, in order. */
const FLAT = Object.freeze({
  'money.pay': ['kind', 'amount', 'reason'],
  'money.charge': ['kind', 'amount', 'reason'],
  'money.move': ['from', 'to', 'amount'],
  'inventory.grant': ['itemId', 'quantity', 'reason'],
  'inventory.takeItem': ['itemId', 'quantity', 'reason'],
  'data.set': ['key', 'value', 'expectedVersion'],
});

/**
 * `fsxQuick` for the SDK, with plain arguments instead of tables. With
 * `known` the SDK builds the receipt from what it sent and what earlier
 * receipts said, and the answer is only what it lacks: the new version, or
 * true.
 */
exports('fsxQuickFlat', (method, known, sessionId, generation, operationId, a, b, c) => {
  if (!cfg) return false;
  const names = Object.hasOwn(FLAT, method) ? FLAT[method] : null;
  if (!names) return null;
  const receipt = quick(method, { sessionId, generation }, { [names[0]]: a, [names[1]]: b, [names[2]]: c }, operationId, true);
  if (!receipt) return null;
  if (method === 'data.set') return receipt.result.version;
  if (!known || method === 'inventory.takeItem' || receipt.result.instanceIds) return JSON.stringify(receipt);
  return method === 'inventory.grant' ? receipt.result.version : true;
});

recall();
})();
