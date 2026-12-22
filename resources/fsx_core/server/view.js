// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * Server-side player views for the fsx_core adapter. Loads before
 * server/adapter.js.
 *
 * - Fields: `profile`, and with their modules `job`, `groups`, `balance`,
 *   `accounts` (with `[economy.accounts]`), `inventory`, `status` and
 *   `primaries` (with `[groups.types]`) and `licenses`
 *   (with `[licenses.<id>]`). A
 *   null field is absent (no primary job). Each field
 *   needs its read grant; the default view copy is the profile, the job
 *   when present and granted, and the revision.
 * - Index: every installed change, repair and close also places or drops
 *   the view in the local group indexes (server/roster.js), in the same
 *   scheduler turn, so ready counts never include a repairing view.
 * - Batches: one `changes` frame is applied whole, without yielding. Old
 *   generations and already applied revisions are ignored. A missing base
 *   or a contradictory update installs nothing and repairs that view.
 * - Repair: one outstanding per view. Reads and gameplay calls for the view
 *   return NOT_READY until the replacement snapshot is installed and
 *   acknowledged; then `player.resynced` fires. A repair that fails or
 *   times out closes the binding and binds the player again.
 * - Requires: a success that names a revision of the caller's view is
 *   delivered only if that revision is installed. Stream order puts the
 *   batch before the result, so otherwise it is unreachable: the caller
 *   gets OUTCOME_UNKNOWN and the view is repaired.
 */
(function (root) {
  const W = root.FSXWire
    || (typeof module === 'object' && module && typeof require === 'function' ? require('./wire.js') : null);
  /** The read grant covering each projected field. */
  const READ = Object.freeze({
    profile: 'profile.read',
    job: 'groups.read',
    groups: 'groups.read',
    balance: 'money.read',
    accounts: 'money.read',
    inventory: 'inventory.read',
    status: 'status.read',
    session: 'session.read',
    primaries: 'groups.read',
    // The character's licences, by licence ID.
    licenses: 'licenses.read',
  });
  /** A repair must arrive within 5 s. */
  const REPAIR_MS = 5000;

  const err = (code, message, retry) => ({ code, message, retry });
  // Detached copies: scalars as they are, objects copied without a JSON text
  // round trip. Without server/wire.js, a JSON round trip gives the same result.
  const copy = W ? W.detach : (v) => JSON.parse(JSON.stringify(v));
  /** Freeze a detached value and everything inside it; returns it. */
  function deepFreeze(v) {
    if (v !== null && typeof v === 'object') {
      Object.freeze(v);
      for (const k of Object.keys(v)) deepFreeze(v[k]);
    }
    return v;
  }
  // Installed values are frozen all the way down, so no installed object
  // changes in place and an unchanged field keeps its identity from one
  // revision to the next.
  const install = (v) => deepFreeze(copy(v));
  const isField = (f) => typeof f === 'string' && Object.hasOwn(READ, f);

  /** Convert the canonical session position and heading strings to SDK numbers. */
  function sessionValue(value) {
    const out = copy(value);
    if (out.position) {
      for (const axis of ['x', 'y', 'z', 'heading']) out.position[axis] = Number(out.position[axis]);
    }
    return out;
  }

  /** Whether `grants` may read `field`; the revision also guards duty. */
  function readable(grants, field) {
    if (field === 'revision') return grants.includes('profile.read') || grants.includes('groups.duty');
    return isField(field) && grants.includes(READ[field]);
  }

  /** A copied field of an installed view, or the default view copy. */
  function read(view, rev, grants, field) {
    const forbidden = [null, err('FORBIDDEN', 'this resource may not read that field', 'never')];
    if (field === undefined || field === null) {
      if (!readable(grants, 'profile')) return forbidden;
      const out = { profile: copy(view.profile) };
      if (view.job !== undefined && view.job !== null && readable(grants, 'job')) out.job = copy(view.job);
      out.revision = String(rev);
      return [out, null];
    }
    if (field === 'revision') return readable(grants, field) ? [String(rev), null] : forbidden;
    if (!isField(field)) return [null, err('UNSUPPORTED', 'unknown field', 'fix')];
    if (!readable(grants, field)) return forbidden;
    if (!Object.hasOwn(view, field)) return [null, err('UNSUPPORTED', 'the module for this field is not enabled', 'fix')];
    if (view[field] === null) return [null, err('NO_JOB', 'no primary job', 'never')];
    return [field === 'session' ? sessionValue(view[field]) : copy(view[field]), null];
  }

  /**
   * A `fields` filter for `player.changed`: a nonempty list of field
   * names. With known grants, each must be readable. Returns
   * `{ fields }` or `{ error }`.
   */
  function interests(list, grants, known) {
    if (!Array.isArray(list) || list.length === 0 || list.length > Object.keys(READ).length) {
      return { error: err('INVALID_ARGUMENT', 'fields must list field names', 'fix') };
    }
    for (const f of list) {
      if (!isField(f)) return { error: err('INVALID_ARGUMENT', 'unknown field in filter', 'fix') };
      if (known && !readable(grants, f)) return { error: err('FORBIDDEN', 'this resource may not read that field', 'never') };
    }
    return { fields: [...new Set(list)] };
  }

  /**
   * Plan one update against an installed view at `rev`: the next frozen
   * view and the changed field names, or why the view must be repaired.
   */
  function plan(view, rev, u) {
    if (BigInt(u.baseRev) !== rev) return { repair: 'missing base revision' };
    if (BigInt(u.rev) !== rev + 1n) return { repair: 'revision does not follow its base' };
    const next = { ...view };
    const fields = [];
    for (const [k, v] of Object.entries(u.set)) {
      if (!isField(k) || !Object.hasOwn(view, k) || v === null) return { repair: 'unknown or null field' };
      next[k] = install(v);
      fields.push(k);
    }
    for (const k of u.remove) {
      if (!isField(k) || !Object.hasOwn(view, k) || fields.includes(k)) return { repair: 'contradictory removal' };
      next[k] = null;
      fields.push(k);
    }
    if (fields.length === 0) return { repair: 'empty update' };
    return { view: Object.freeze(next), rev: rev + 1n, fields };
  }

  /**
   * deps: lookup(sessionId) -> { src, record } | null; request(kind,
   * payload, cb) -> local refusal or null; rebind(src, record, why);
   * changed(src, record, rev, fields); resynced(src, record, rev);
   * mark(event, fields); timers { setTimeout, clearTimeout }; and
   * optionally index { place(record), drop(record) } (server/roster.js).
   */
  function create(d) {
    let repairs = 0;
    const index = d.index || { place() {}, drop() {} };

    function stop(rep) {
      if (rep.timer) d.timers.clearTimeout(rep.timer);
      rep.timer = null;
    }

    function fail(src, record, rep, why) {
      if (record.repair !== rep) return;
      stop(rep);
      record.repair = null;
      d.rebind(src, record, `view repair failed: ${why}`);
    }

    /** Mark a ready view repairing and request a current snapshot. */
    function start(src, record, why) {
      if (record.repair || record.state !== 'ready') return;
      const rep = { syncId: `r${++repairs}`, installed: false, again: false, timer: null };
      record.repair = rep;
      index.drop(record); // counts cover ready players only
      d.mark('view.repair', { source: src, reason: why, rev: String(record.rev) });
      rep.timer = d.timers.setTimeout(() => fail(src, record, rep, 'timeout'), REPAIR_MS);
      if (rep.timer && typeof rep.timer.unref === 'function') rep.timer.unref();
      const payload = { sessionId: record.sessionId, generation: record.generation, lastRev: String(record.rev), syncId: rep.syncId };
      const refused = d.request('repair', payload, (r) => {
        if (r.error) fail(src, record, rep, r.error.code);
      });
      if (refused) fail(src, record, rep, refused.code);
    }

    function applyOne(u) {
      const hit = d.lookup(u.sessionId);
      if (!hit) return;
      const { src, record } = hit;
      const live = record.state === 'ready' && record.generation === u.generation && record.view !== null;
      const p = record.pendingSelect;
      const target = live ? record : p && p.view && p.generation === u.generation ? p : null;
      if (!target) return; // an old generation, or nothing installed yet
      const rep = live ? record.repair : null;
      if (rep && !rep.installed) return; // discarded until the replacement snapshot
      if (BigInt(u.rev) <= target.rev) return; // already applied
      const planned = plan(target.view, target.rev, u);
      if (planned.repair) {
        if (!live) {
          p.view = null; // the selection cannot be trusted: it reports and fences
        } else if (rep) {
          rep.installed = false;
          rep.again = true;
        } else {
          start(src, record, planned.repair);
        }
        return;
      }
      target.view = planned.view;
      target.rev = planned.rev;
      if (live && !rep) {
        index.place(record);
        d.changed(src, record, planned.rev, planned.fields);
      }
    }

    /** Apply one atomic batch in stream order, without yielding. */
    function apply(batch) {
      for (const u of batch.updates) applyOne(u);
    }

    /** A repair snapshot: install it, then acknowledge with `installed`. */
    function snapshot(snap) {
      const hit = d.lookup(snap.sessionId);
      if (!hit) return;
      const { src, record } = hit;
      const rep = record.repair;
      if (!rep || rep.syncId !== snap.syncId || record.generation !== snap.generation) return;
      record.view = install(snap.view);
      record.rev = BigInt(snap.rev);
      rep.installed = true;
      const ack = { sessionId: snap.sessionId, generation: snap.generation, syncId: snap.syncId, rev: snap.rev };
      const refused = d.request('installed', ack, (r) => {
        if (record.repair !== rep) return;
        if (r.error) return fail(src, record, rep, r.error.code);
        stop(rep);
        record.repair = null;
        if (rep.again) return start(src, record, 'gap during repair');
        index.place(record);
        d.resynced(src, record, record.rev);
      });
      if (refused) fail(src, record, rep, refused.code);
    }

    /**
     * Whether the revision a result requires is installed for the caller's
     * current view. Returns null when it is, otherwise why it never will
     * be; a missing revision starts a repair.
     */
    function settle(at, requires, current) {
      const r = at.record;
      if (!current || r.state !== 'ready' || requires.sessionId !== r.sessionId || requires.generation !== r.generation) {
        return 'generation gone';
      }
      if (r.repair) return 'superseded by a repair';
      if (r.rev !== null && r.rev >= BigInt(requires.rev)) return null;
      start(at.src, r, 'required revision missing');
      return 'required revision missing';
    }

    /** The view's generation ended: forget its repair. */
    function closed(record) {
      if (record.repair) stop(record.repair);
      record.repair = null;
      index.drop(record);
    }

    return Object.freeze({ apply, snapshot, start, settle, closed });
  }

  const api = Object.freeze({ READ, REPAIR_MS, readable, read, sessionValue, interests, plan, create, install });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXView = api;
})(globalThis);
