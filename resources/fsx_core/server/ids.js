// SPDX-License-Identifier: GPL-3.0-only
'use strict';
/*
 * Local player-reference index for the fsx_core adapter. Loads before
 * server/view.js and server/adapter.js.
 *
 * Every ready view carries `profile.characterId` and `profile.numbers`
 * ({ <kind> = value }, unique per kind across the world). The index maps a
 * character ID and each public number to the ready player record holding
 * it, updated in the same scheduler turn as the view change (the same
 * place/drop calls that feed server/roster.js), so a lookup is one or two
 * Map reads and never a scan or a core round trip. Only ready records are
 * indexed: a view under repair, loading or closed is absent. Answers are
 * advisory and never authorize anything; the core checks every operation.
 *
 * A re-place with the same character and numbers (every view change of a
 * ready player) touches no map. Installed views are frozen all the way
 * down and an unchanged field keeps its identity from one revision to the
 * next, so when the record's `profile` is the same frozen object as at the
 * last placement nothing can have moved and nothing is recomputed; otherwise
 * one key string is compared.
 */
(function (root) {
  /** Whether a player record belongs in the ready indexes (as roster.js). */
  function ready(record) {
    return record.state === 'ready' && record.view !== null && record.view !== undefined && !record.repair;
  }

  /** What one ready view adds: its character ID and `[kind, value]` pairs. */
  function entryOf(view) {
    const p = view.profile;
    const characterId = p && typeof p.characterId === 'string' ? p.characterId : null;
    const numbers = [];
    if (p && p.numbers && typeof p.numbers === 'object') {
      for (const kind of Object.keys(p.numbers).sort()) {
        const value = p.numbers[kind];
        if (typeof value === 'string' && value !== '') numbers.push([kind, value]);
      }
    }
    const key = characterId + '\u0000' + numbers.map((n) => n.join('\u0001')).join('\u0000');
    return { characterId, numbers, key, profile: settled(p) ? p : null };
  }

  /** Whether a profile is a frozen value whose index inputs cannot change in place. */
  function settled(p) {
    return !!p && typeof p === 'object' && Object.isFrozen(p)
      && (p.numbers === null || p.numbers === undefined || typeof p.numbers !== 'object' || Object.isFrozen(p.numbers));
  }

  function create() {
    // player record -> its entry while indexed
    const placed = new Map();
    // character ID -> record
    const byCharacter = new Map();
    // public number value -> Map(kind -> record); a value may repeat across kinds
    const byNumber = new Map();

    function unlink(record, e) {
      if (e.characterId !== null && byCharacter.get(e.characterId) === record) byCharacter.delete(e.characterId);
      for (const [kind, value] of e.numbers) {
        const kinds = byNumber.get(value);
        if (!kinds || kinds.get(kind) !== record) continue;
        kinds.delete(kind);
        if (kinds.size === 0) byNumber.delete(value); // no empty maps linger
      }
    }

    /** Take a record out of the index. Idempotent. */
    function drop(record) {
      const e = placed.get(record);
      if (!e) return;
      placed.delete(record);
      unlink(record, e);
    }

    /** Index a record from its installed view, or drop it if not ready. */
    function place(record) {
      if (!ready(record)) return drop(record);
      const old = placed.get(record);
      // The same frozen profile as at the last placement: nothing moved.
      if (old && old.profile !== null && old.profile === record.view.profile) return;
      const e = entryOf(record.view);
      if (old && old.key === e.key) {
        old.profile = e.profile; // unchanged: the next re-place compares identity
        return;
      }
      if (old) unlink(record, old);
      placed.set(record, e);
      if (e.characterId !== null) byCharacter.set(e.characterId, record);
      for (const [kind, value] of e.numbers) {
        let kinds = byNumber.get(value);
        if (!kinds) {
          kinds = new Map();
          byNumber.set(value, kinds);
        }
        kinds.set(kind, record);
      }
    }

    /** The ready record of a character, or null. */
    function character(characterId) {
      return byCharacter.get(characterId) || null;
    }

    /** The ready record holding public number `value` of `kind`, or null. */
    function number(kind, value) {
      const kinds = byNumber.get(value);
      return (kinds && kinds.get(kind)) || null;
    }

    /** Every ready record holding `value` under any kind (0, 1 or more). */
    function anyNumber(value) {
      const kinds = byNumber.get(value);
      return kinds ? [...new Set(kinds.values())] : [];
    }

    /** Forget everything: a new link starts with no ready view. */
    function clear() {
      placed.clear();
      byCharacter.clear();
      byNumber.clear();
    }

    /** Slow check that the index equals what `records` imply; null or the first difference. */
    function verify(records) {
      let indexed = 0;
      let numbers = 0;
      for (const r of records) {
        if (!ready(r)) {
          if (placed.has(r)) return 'a record that is not ready is indexed';
          continue;
        }
        indexed++;
        const e = entryOf(r.view);
        if (e.characterId !== null && byCharacter.get(e.characterId) !== r) return `character ${e.characterId} differs`;
        for (const [kind, value] of e.numbers) {
          numbers++;
          if (number(kind, value) !== r) return `number ${kind} ${value} differs`;
        }
      }
      if (indexed !== placed.size) return `indexed ${placed.size} records, expected ${indexed}`;
      let have = 0;
      for (const kinds of byNumber.values()) have += kinds.size;
      if (have !== numbers) return `indexed ${have} numbers, expected ${numbers}`;
      return null;
    }

    return Object.freeze({
      place, drop, clear, verify, character, number, anyNumber, all: () => [...placed.keys()], size: () => placed.size,
    });
  }

  const api = Object.freeze({ create });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXIds = api;
})(globalThis);
