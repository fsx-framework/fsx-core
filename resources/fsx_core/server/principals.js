// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * ACE principals for bound players. Loads before server/extensions.js, which
 * wires it to the adapter's player lifecycle and the `moderation.check` staff
 * roles.
 *
 * Per player source the module keeps what it added and moves to what the
 * player should hold, with one `add_principal` or `remove_principal`
 * command per difference, child `player.<source>`:
 * - `fsx.staff.<role>` for each staff role, from bind to unbind;
 * - `fsx.group.<id>` and `fsx.group.<id>.<grade>` for each membership and
 *   `fsx.job.<id>` for the primary job, from the loaded view, after every
 *   change of `groups` or `job`, until logout or unbind.
 * A new binding on a source first removes whatever an earlier one left.
 * Every name is checked against its key rule before it reaches a console
 * command, so no input can add a second command.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(function (root) {
  /** A group key, as server/roster.js checks it. */
  const GROUP = /^[a-z][a-z0-9._-]{0,47}$/;
  /** A staff role: 1-32 of a-z and _. */
  const ROLE = /^[a-z_]{1,32}$/;
  const MAX_GRADE = 255;

  /** The group and job principals a view implies, or the bad entry. */
  function groupPrincipals(view) {
    const out = new Set();
    let bad = 0;
    const groups = view && Array.isArray(view.groups) ? view.groups : [];
    for (const m of groups) {
      if (!m || typeof m.groupId !== 'string' || !GROUP.test(m.groupId)
        || !Number.isInteger(m.grade) || m.grade < 0 || m.grade > MAX_GRADE) {
        bad++;
        continue;
      }
      out.add(`fsx.group.${m.groupId}`);
      out.add(`fsx.group.${m.groupId}.${m.grade}`);
    }
    const job = view && view.job;
    if (job && typeof job === 'object') {
      if (typeof job.groupId === 'string' && GROUP.test(job.groupId)) out.add(`fsx.job.${job.groupId}`);
      else bad++;
    }
    return { set: out, bad };
  }

  /** The staff principals of a role list, or the bad entry count. */
  function staffPrincipals(roles) {
    const out = new Set();
    let bad = 0;
    for (const r of Array.isArray(roles) ? roles : []) {
      if (typeof r === 'string' && ROLE.test(r)) out.add(`fsx.staff.${r}`);
      else bad++;
    }
    return { set: out, bad };
  }

  /**
   * deps: `execute(command)` runs one console command; `mark(event,
   * fields)`; `changed(src)` is told after a player's principals moved.
   */
  function create(d) {
    // src -> { staff: Set, groups: Set }
    const held = new Map();

    function entry(src) {
      let e = held.get(src);
      if (!e) {
        e = { staff: new Set(), groups: new Set() };
        held.set(src, e);
      }
      return e;
    }

    /** Move one part of `src`'s principals to `next`. */
    function move(src, part, next) {
      if (!Number.isInteger(src) || src < 1) return;
      const e = entry(src);
      const have = e[part];
      let moved = false;
      for (const p of have) {
        if (!next.has(p)) {
          d.execute(`remove_principal player.${src} ${p}`);
          have.delete(p);
          moved = true;
        }
      }
      for (const p of next) {
        if (!have.has(p)) {
          d.execute(`add_principal player.${src} ${p}`);
          have.add(p);
          moved = true;
        }
      }
      if (e.staff.size === 0 && e.groups.size === 0) held.delete(src);
      if (moved) d.changed(src);
    }

    /** The staff roles of a bound player. */
    function staff(src, roles) {
      const { set, bad } = staffPrincipals(roles);
      if (bad > 0) d.mark('principals.skipped', { source: src, kind: 'staff', count: bad });
      move(src, 'staff', set);
    }

    /** The memberships and primary job of a ready view. */
    function view(src, v) {
      const { set, bad } = groupPrincipals(v);
      if (bad > 0) d.mark('principals.skipped', { source: src, kind: 'group', count: bad });
      move(src, 'groups', set);
    }

    /** Logout: the character's principals go, the account's stay. */
    function logout(src) {
      move(src, 'groups', new Set());
    }

    /** Unbind, drop or a new binding on the source: everything goes. */
    function clear(src) {
      move(src, 'groups', new Set());
      move(src, 'staff', new Set());
    }

    function clearAll() {
      for (const src of [...held.keys()]) clear(src);
    }

    /** What `src` holds now, sorted. */
    function of(src) {
      const e = held.get(src);
      return e ? [...e.staff, ...e.groups].sort() : [];
    }

    return Object.freeze({ staff, view, logout, clear, clearAll, of });
  }

  const api = Object.freeze({ GROUP, ROLE, groupPrincipals, staffPrincipals, create });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXPrincipals = api;
})(globalThis);
