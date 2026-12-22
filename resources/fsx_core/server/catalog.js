// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * The group catalog cache of the fsx_core adapter. Loads before server/adapter.js.
 *
 * The core answers `groups.catalog` from its configuration in pages of
 * grades; the configuration is fixed for the core's process, so one read
 * per link is enough. The first resource holding `groups.read` that
 * registers on a link reads every page as itself, before its registration
 * settles; later readers wait for that read or find it cached. A failed
 * read leaves nothing cached, and the next group reader's registration
 * tries again. A new link clears the cache: a restarted core may have a
 * reloaded configuration.
 *
 * The cached value is `{ configDigest, types = { [type] = { maxMemberships,
 * primary } }, groups = { [groupId] = { label, type, managerMinGrade,
 * defaultDuty, account, accountMinGrade?, grades = { { grade, label,
 * salary, offDutyPay } } } } }`, frozen. It is advisory and authorizes
 * nothing: the core checks every call.
 */
(function (root) {
  /** Pages read at most: 1,048,576 grades of 32 per page. */
  const MAX_PAGES = 32768;

  function freeze(v) {
    if (v !== null && typeof v === 'object') {
      for (const k of Object.keys(v)) freeze(v[k]);
      Object.freeze(v);
    }
    return v;
  }

  /** Merge one page into `into`; false when the page is unreadable. */
  function merge(into, page) {
    if (page === null || typeof page !== 'object' || typeof page.configDigest !== 'string'
      || !Array.isArray(page.types) || !Array.isArray(page.groups)) return false;
    if (into.configDigest === null) into.configDigest = page.configDigest;
    if (page.configDigest !== into.configDigest) return false;
    for (const t of page.types) {
      if (!t || typeof t.type !== 'string') return false;
      into.types[t.type] = { maxMemberships: t.maxMemberships, primary: t.primary === true };
    }
    for (const g of page.groups) {
      if (!g || typeof g.groupId !== 'string' || !Array.isArray(g.grades)) return false;
      let held = into.groups[g.groupId];
      if (!held) {
        held = { ...g, grades: [] };
        delete held.groupId;
        into.groups[g.groupId] = held;
      }
      held.grades.push(...g.grades.map((grade) => ({ ...grade })));
    }
    return true;
  }

  /** `mark(event, fields)` logs. */
  function create(o) {
    let cached = null;
    // The read in flight: its waiters and the round it belongs to.
    let loading = null;
    let round = 0;

    function finish(value) {
      const waiters = loading ? loading.waiters : [];
      loading = null;
      cached = value;
      for (const done of waiters) {
        try {
          done();
        } catch {
          o.mark('catalog.waiter_failed', {});
        }
      }
    }

    /**
     * Make sure the catalog is cached, reading it as `name`/`instance` over
     * `link` if needed, then call `done()` once.
     */
    function load(link, name, instance, done) {
      if (cached) return done();
      if (loading) {
        loading.waiters.push(done);
        return undefined;
      }
      const mine = ++round;
      loading = { waiters: [done] };
      const into = { configDigest: null, types: {}, groups: {} };
      let pages = 0;
      const fail = (reason) => {
        if (mine !== round) return;
        o.mark('catalog.failed', { resource: name, reason });
        finish(null);
      };
      const read = (cursor) => {
        const input = typeof cursor === 'string' ? { cursor } : {};
        const refused = link
          ? link.request('call', { resource: name, instance, method: 'groups.catalog', input }, {}, (r) => {
            if (mine !== round) return;
            if (r.error) return fail(r.error.code);
            pages++;
            if (!merge(into, r.value)) return fail('unreadable');
            const next = r.value.nextCursor;
            if (next === undefined) return finish(freeze(into));
            if (typeof next !== 'string' || next === cursor || pages >= MAX_PAGES) return fail('unreadable');
            return read(next);
          })
          : { code: 'UNAVAILABLE' };
        if (refused) fail(refused.code);
      };
      read(undefined);
      return undefined;
    }

    /** Forget the catalog and any read in flight; its waiters still run. */
    function clear() {
      round++;
      if (loading) finish(null);
      cached = null;
    }

    /** The cached catalog, or null. */
    function get() {
      return cached;
    }

    /** IDs of the cached groups of `type`, in ID order. */
    function groupsOfType(type) {
      if (!cached) return [];
      return Object.keys(cached.groups).filter((id) => cached.groups[id].type === type).sort();
    }

    return Object.freeze({ load, clear, get, groupsOfType });
  }

  const api = Object.freeze({ create, merge });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXCatalog = api;
})(globalThis);
