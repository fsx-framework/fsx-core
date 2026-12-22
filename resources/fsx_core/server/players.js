// SPDX-License-Identifier: GPL-3.0-only
'use strict';
/*
 * Player references. Loads after server/adapter.js and reads its ready
 * indexes: server/ids.js for characters and public numbers, server/roster.js
 * for groups. Both are local and advisory, like FSX.actor: an answer is a `{
 * source, actor }` entry of a ready player at the moment of the call, never
 * authorization. The core checks every operation made with the handle.
 *
 * Every call needs a registered calling resource (no invoking resource
 * reads anything). A server ID needs no grant (FSX.actor gives the same). A character ID or
 * public number needs `profile.lookup`, the grant of character.lookup,
 * because it links a public number to a player in the world. A group
 * filter needs `groups.read`, as FSX.groups.count.
 */
(() => {
  const Adapter = globalThis.FSXAdapter;
  const MAX_SOURCE = 65535;
  const ID = /^[A-Za-z0-9._:-]{1,64}$/;
  const KIND = /^[a-z][a-z0-9_]{0,31}$/;
  const NUMBER = /^[\x21-\x7e]{1,32}$/;

  /** The calling resource, registered and holding `grant` (if any), or a refusal. */
  function caller(grant, what = 'do that') {
    const who = Adapter.consumer();
    if (who.error) return [null, who.error];
    if (who.entry.denied) return [null, Adapter.err('FORBIDDEN', 'this resource is not configured for the core', 'never')];
    if (!who.entry.registered) return [null, Adapter.err('NOT_READY', 'resource is not registered yet', 'refresh')];
    if (grant && !who.entry.grants.includes(grant)) return [null, Adapter.err('FORBIDDEN', `this resource may not ${what}`, 'never')];
    return null;
  }

  function ready(record) {
    return !!record && record.state === 'ready' && !!record.view && !record.repair;
  }

  /** `{ source, actor }` for a ready record, or null. */
  function entry(record) {
    if (!ready(record)) return null;
    const source = Adapter.sourceOf(record.sessionId);
    return source === null ? null : { source, actor: Adapter.handleOf(record) };
  }

  const invalid = (text) => [null, Adapter.err('INVALID_ARGUMENT', text, 'fix')];

  /** The ready record a number reference names, or a refusal. */
  function byNumber(ref) {
    if (typeof ref.value !== 'string' || !NUMBER.test(ref.value)) return invalid('value must be a public number');
    if (ref.kind !== undefined && ref.kind !== null) {
      if (typeof ref.kind !== 'string' || !KIND.test(ref.kind)) return invalid('kind must be a number kind');
      const r = Adapter.ids.number(ref.kind, ref.value) || Adapter.ids.number(ref.kind, ref.value.toUpperCase());
      return [r, null];
    }
    let found = Adapter.ids.anyNumber(ref.value);
    if (found.length === 0) found = Adapter.ids.anyNumber(ref.value.toUpperCase());
    if (found.length > 1) return invalid('that value is a number of several players; give its kind');
    return [found[0] || null, null];
  }

  const api = {
    /**
     * Local: the ready player `ref` names, as `[{ source, actor }, null]`,
     * `[null, null]` when none is online, or `[null, err]`. `ref` is a
     * server ID, `{ characterId }`, or `{ kind?, value }` for a public number
     * (without `kind`, any kind; a value held under two kinds is refused).
     */
    fsxFind(ref) {
      // The caller first: no invoking resource reads anything.
      const unknown = caller(null);
      if (unknown) return unknown;
      if (typeof ref === 'number') {
        if (!Number.isInteger(ref) || ref < 1 || ref > MAX_SOURCE) return invalid('a server ID is 1 to 65535');
        return [entry(Adapter.player(ref)), null];
      }
      if (ref === null || typeof ref !== 'object' || Array.isArray(ref)) {
        return invalid('ref must be a server ID, { characterId } or { kind?, value }');
      }
      if (!Adapter.consumer().entry.grants.includes('profile.lookup')) {
        return [null, Adapter.err('FORBIDDEN', 'this resource may not look up characters', 'never')];
      }
      if (ref.characterId !== undefined) {
        if (typeof ref.characterId !== 'string' || !ID.test(ref.characterId)) return invalid('characterId must be a character ID');
        return [entry(Adapter.ids.character(ref.characterId)), null];
      }
      const [record, error] = byNumber(ref);
      return error ? [null, error] : [entry(record), null];
    },
    /**
     * Local: ready players as `{ source, actor }` entries ordered by server
     * ID: all of them, or with `{ group, minGrade?, onDuty? }` the members
     * of a group (at `minGrade` or above; `onDuty` for those on duty with it
     * as their primary job).
     */
    fsxPlayers(filter) {
      const unknown = caller(null);
      if (unknown) return unknown;
      let records;
      if (filter === undefined || filter === null) {
        records = Adapter.ids.all();
      } else {
        if (typeof filter !== 'object' || Array.isArray(filter)) return invalid('filter must be { group, minGrade?, onDuty? }');
        if (!FSXView.readable(Adapter.consumer().entry.grants, 'groups')) {
          return [null, Adapter.err('FORBIDDEN', 'this resource may not read groups', 'never')];
        }
        const grade = filter.minGrade === undefined || filter.minGrade === null ? 0 : filter.minGrade;
        if (!FSXRoster.validGroup(filter.group) || !FSXRoster.validGrade(grade)) {
          return invalid('group must be a group key and minGrade 0 to 255');
        }
        if (filter.onDuty !== undefined && filter.onDuty !== null && typeof filter.onDuty !== 'boolean') {
          return invalid('onDuty must be a boolean');
        }
        records = Adapter.roster.list(filter.group, filter.onDuty === true);
        if (grade > 0) records = records.filter((r) => FSXRoster.holds(r.view, filter.group, grade));
      }
      const out = [];
      for (const r of records) {
        const e = entry(r);
        if (e) out.push(e);
      }
      out.sort((a, b) => a.source - b.source);
      return [out, null];
    },
    /**
     * Local: joined players whose ped is within `radius` metres of `coords`,
     * in routing bucket `bucket` when given, closest first, as `{ source,
     * distance, actor? }` (the actor of a ready player). Server ped positions
     * under OneSync; no grant.
     */
    fsxPlayersNear(coords, radius, bucket) {
      const unknown = caller(null);
      if (unknown) return unknown;
      const at = FSXEntities.point(coords);
      if (!at) return invalid('coords must be { x, y, z } in metres');
      if (typeof radius !== 'number' || !(radius > 0) || radius > 100000) return invalid('radius must be 0 to 100000 metres');
      if (bucket !== undefined && bucket !== null && (!Number.isInteger(bucket) || bucket < 0)) return invalid('bucket must be a routing bucket');
      const fn = (name) => (typeof globalThis[name] === 'function' ? globalThis[name] : null);
      const [list, ped, where, bucketOf] = [fn('getPlayers'), fn('GetPlayerPed'), fn('GetEntityCoords'), fn('GetPlayerRoutingBucket')];
      if (!list || !ped || !where) return [null, Adapter.err('UNSUPPORTED', 'this host has no server ped positions', 'never')];
      const reach = radius * radius;
      const out = [];
      for (const s of list()) {
        const source = Number(s);
        if (!Number.isInteger(source) || source < 1) continue;
        if (bucket !== undefined && bucket !== null && (!bucketOf || Number(bucketOf(String(source))) !== bucket)) continue;
        const p = ped(String(source));
        const c = p ? FSXEntities.point(where(p)) : null;
        if (!c) continue;
        const d2 = (c.x - at.x) ** 2 + (c.y - at.y) ** 2 + (c.z - at.z) ** 2;
        if (d2 > reach) continue;
        const e = entry(Adapter.player(source));
        const near = { source, distance: Math.sqrt(d2) };
        if (e && e.source === source) near.actor = e.actor;
        out.push(near);
      }
      out.sort((a, b) => a.distance - b.distance || a.source - b.source);
      return [out, null];
    },
  };

  for (const [name, fn] of Object.entries(api)) exports(name, fn);
  if (typeof module === 'object' && module && module.exports) module.exports = api;
})();
