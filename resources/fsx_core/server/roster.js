// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * Local group indexes for the fsx_core adapter. Loads before server/view.js
 * and server/adapter.js.
 *
 * Every ready view carries `groups` (each membership as { groupId, grade },
 * ordered by group ID) and `job` (the primary group with session duty).
 * The index keeps a ready-member set per group and an on-duty set per
 * primary group, updated in the same scheduler turn as the view change, so
 * a count reads one set size. Counts cover ready players only: a view
 * under repair, loading or closed is out of both sets. Both answers are
 * advisory and never authorize anything; the core checks every operation.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(function (root) {
  const GROUP = /^[a-z][a-z0-9._-]{0,47}$/;
  const MAX_GRADE = 255;

  /** A group catalog key. */
  function validGroup(id) {
    return typeof id === 'string' && GROUP.test(id);
  }

  /** A grade from 0 to 255. */
  function validGrade(n) {
    return Number.isInteger(n) && n >= 0 && n <= MAX_GRADE;
  }

  /** Whether an installed view holds `groupId` at `minGrade` or above. */
  function holds(view, groupId, minGrade) {
    const list = Array.isArray(view.groups) ? view.groups : [];
    return list.some((m) => m.groupId === groupId && m.grade >= minGrade);
  }

  /** Whether a player record belongs in the ready indexes. */
  function ready(record) {
    return record.state === 'ready' && record.view !== null && record.view !== undefined && !record.repair;
  }

  /** Whether a view's index inputs are frozen values that cannot change in place. */
  function settled(view) {
    const fixed = (v) => v === null || v === undefined || typeof v !== 'object' || Object.isFrozen(v);
    return fixed(view.groups) && fixed(view.job);
  }

  /** What one ready view adds to the indexes. */
  function entryOf(view) {
    const groups = Array.isArray(view.groups) ? view.groups.map((m) => m.groupId) : [];
    const job = view.job;
    const duty = job && job.duty === true && typeof job.groupId === 'string' ? job.groupId : null;
    return { groups, duty };
  }

  function addTo(index, key, record) {
    let set = index.get(key);
    if (!set) {
      set = new Set();
      index.set(key, set);
    }
    set.add(record);
  }

  function removeFrom(index, key, record) {
    const set = index.get(key);
    if (!set) return;
    set.delete(record);
    if (set.size === 0) index.delete(key); // no empty sets linger
  }

  function create() {
    // player record -> its entry while indexed
    const placed = new Map();
    // group ID -> records of ready members
    const members = new Map();
    // primary group ID -> records on duty for it
    const onDuty = new Map();

    /** Take a record out of both indexes. Idempotent. */
    function drop(record) {
      const e = placed.get(record);
      if (!e) return;
      placed.delete(record);
      for (const g of e.groups) removeFrom(members, g, record);
      if (e.duty !== null) removeFrom(onDuty, e.duty, record);
    }

    /**
     * Index a record from its installed view, or drop it if not ready. The
     * entry depends only on the view's `groups` and `job`; installed values
     * are frozen and a change replaces them, so when both are the same
     * frozen objects as at the last placement nothing moves. Otherwise only
     * the memberships that differ move.
     */
    function place(record) {
      if (!ready(record)) {
        drop(record);
        return;
      }
      const view = record.view;
      const old = placed.get(record);
      if (old && old.groupsRef === view.groups && old.jobRef === view.job && settled(view)) return;
      const e = entryOf(view);
      e.groupsRef = view.groups;
      e.jobRef = view.job;
      if (!old) {
        for (const g of e.groups) addTo(members, g, record);
        if (e.duty !== null) addTo(onDuty, e.duty, record);
        placed.set(record, e);
        return;
      }
      const kept = new Set(e.groups);
      for (const g of old.groups) if (!kept.has(g)) removeFrom(members, g, record);
      for (const g of e.groups) addTo(members, g, record);
      if (old.duty !== e.duty) {
        if (old.duty !== null) removeFrom(onDuty, old.duty, record);
        if (e.duty !== null) addTo(onDuty, e.duty, record);
      }
      placed.set(record, e);
    }

    /** Ready members of a group, or those on duty with it as primary. */
    function count(groupId, dutyOnly) {
      const set = (dutyOnly ? onDuty : members).get(groupId);
      return set ? set.size : 0;
    }

    /** The ready records counted by `count`, in no set order. */
    function list(groupId, dutyOnly) {
      const set = (dutyOnly ? onDuty : members).get(groupId);
      return set ? [...set] : [];
    }

    /** Forget everything: a new link starts with no ready view. */
    function clear() {
      placed.clear();
      members.clear();
      onDuty.clear();
    }

    /**
     * Slow check that both indexes equal what `records` imply. Returns
     * null when they do, otherwise the first difference.
     */
    function verify(records) {
      const want = { members: new Map(), onDuty: new Map() };
      let indexed = 0;
      for (const r of records) {
        if (!ready(r)) {
          if (placed.has(r)) return 'a record that is not ready is indexed';
          continue;
        }
        indexed++;
        const e = entryOf(r.view);
        for (const g of e.groups) addTo(want.members, g, r);
        if (e.duty !== null) addTo(want.onDuty, e.duty, r);
      }
      if (indexed !== placed.size) return `indexed ${placed.size} records, expected ${indexed}`;
      for (const [name, have, expect] of [['members', members, want.members], ['onDuty', onDuty, want.onDuty]]) {
        if (have.size !== expect.size) return `${name}: ${have.size} groups, expected ${expect.size}`;
        for (const [g, set] of expect) {
          const got = have.get(g);
          if (!got || got.size !== set.size || [...set].some((r) => !got.has(r))) return `${name}: ${g} differs`;
        }
      }
      return null;
    }

    return Object.freeze({ place, drop, count, list, clear, verify, size: () => placed.size });
  }

  const api = Object.freeze({ MAX_GRADE, validGroup, validGrade, holds, create });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXRoster = api;
})(globalThis);
