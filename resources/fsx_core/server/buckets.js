// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * Routing bucket helpers. Loads before server/platform.js, which wires it to
 * the natives and the adapter.
 *
 * An index from each joined player to its routing bucket and from each
 * bucket to its players, so `players(bucket)` is one map read and a copy
 * of that bucket's members. The index changes with `set`, a join (bucket
 * 0) and a drop; `get` reads the native and repairs the index, and `sync`
 * (every few seconds) picks up changes other scripts made with the
 * natives directly. The index is local and advisory, like FSX.players.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(function (root) {
  const MAX_BUCKET = 2147483647;
  const MODES = Object.freeze(['strict', 'relaxed', 'inactive']);

  const err = (code, message, retry) => ({ code, message, retry });
  const validBucket = (b) => Number.isInteger(b) && b >= 0 && b <= MAX_BUCKET;

  /**
   * deps: `setPlayer(src, bucket)`, `getPlayer(src)`, `setEntity(entity,
   * bucket)`, `getEntity(entity)`, `exists(entity)`, `setLockdown(bucket,
   * mode)`, `setPopulation(bucket, enabled)`, `joined(src)` whether a
   * player is joined, `online()` joined sources.
   */
  function create(d) {
    // src -> bucket
    const of = new Map();
    // bucket -> Set(src)
    const members = new Map();

    function place(src, bucket) {
      const before = of.get(src);
      if (before === bucket) return;
      if (before !== undefined) {
        const set = members.get(before);
        set.delete(src);
        if (set.size === 0) members.delete(before);
      }
      of.set(src, bucket);
      if (!members.has(bucket)) members.set(bucket, new Set());
      members.get(bucket).add(src);
    }

    function forget(src) {
      const before = of.get(src);
      if (before === undefined) return;
      of.delete(src);
      const set = members.get(before);
      set.delete(src);
      if (set.size === 0) members.delete(before);
    }

    /** The native bucket of a joined player, or null. */
    function nativeOf(src) {
      const n = Number(d.getPlayer(src));
      return validBucket(n) ? n : null;
    }

    function configure(bucket, options) {
      if (options === undefined || options === null) return null;
      if (Array.isArray(options) && options.length === 0) return null; // an empty Lua table
      if (typeof options !== 'object' || Array.isArray(options)) return err('INVALID_ARGUMENT', 'options must be a table', 'fix');
      const { lockdown: mode, population } = options;
      if (mode !== undefined && mode !== null && !MODES.includes(mode)) {
        return err('INVALID_ARGUMENT', 'lockdown must be strict, relaxed or inactive', 'fix');
      }
      if (population !== undefined && population !== null && typeof population !== 'boolean') {
        return err('INVALID_ARGUMENT', 'population must be a boolean', 'fix');
      }
      if (mode) d.setLockdown(bucket, mode);
      if (typeof population === 'boolean') d.setPopulation(bucket, population);
      return null;
    }

    /**
     * Move joined player `src` to `bucket`, applying `options` ({
     * lockdown?, population? }) to that bucket first. Returns null or an
     * error.
     */
    function set(src, bucket, options) {
      if (!Number.isInteger(src) || src < 1 || !d.joined(src)) return err('INVALID_ARGUMENT', 'source must be a joined player', 'fix');
      if (!validBucket(bucket)) return err('INVALID_ARGUMENT', 'bucket must be 0 to 2147483647', 'fix');
      const problem = configure(bucket, options);
      if (problem) return problem;
      d.setPlayer(src, bucket);
      place(src, bucket);
      return null;
    }

    /** A joined player's bucket (read from the game, which repairs the index), or null. */
    function get(src) {
      if (!Number.isInteger(src) || src < 1 || !d.joined(src)) return null;
      const bucket = nativeOf(src);
      if (bucket === null) return of.has(src) ? of.get(src) : null;
      place(src, bucket);
      return bucket;
    }

    /** The joined players the index holds in `bucket`, ordered by source. */
    function players(bucket) {
      if (!validBucket(bucket)) return null;
      const set = members.get(bucket);
      return set ? [...set].sort((a, b) => a - b) : [];
    }

    /** Move a server entity to `bucket`. Returns null or an error. */
    function setEntity(entity, bucket, options) {
      if (!Number.isInteger(entity) || entity < 1 || !d.exists(entity)) return err('INVALID_ARGUMENT', 'entity must be an existing entity', 'fix');
      if (!validBucket(bucket)) return err('INVALID_ARGUMENT', 'bucket must be 0 to 2147483647', 'fix');
      const problem = configure(bucket, options);
      if (problem) return problem;
      d.setEntity(entity, bucket);
      return null;
    }

    /** Set a bucket's entity lockdown mode and, optionally, population. */
    function lockdown(bucket, mode, population) {
      if (!validBucket(bucket)) return err('INVALID_ARGUMENT', 'bucket must be 0 to 2147483647', 'fix');
      if (!MODES.includes(mode)) return err('INVALID_ARGUMENT', 'lockdown must be strict, relaxed or inactive', 'fix');
      return configure(bucket, { lockdown: mode, population });
    }

    /** Reconcile the index with the game for every joined player. */
    function sync() {
      const seen = new Set();
      for (const src of d.online()) {
        seen.add(src);
        const bucket = nativeOf(src);
        if (bucket !== null) place(src, bucket);
      }
      for (const src of [...of.keys()]) if (!seen.has(src)) forget(src);
    }

    return Object.freeze({
      set,
      get,
      players,
      setEntity,
      lockdown,
      sync,
      joined: (src) => place(src, nativeOf(src) ?? 0),
      dropped: forget,
      size: () => of.size,
      buckets: () => members.size,
    });
  }

  const api = Object.freeze({ MAX_BUCKET, MODES, create });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXBuckets = api;
})(globalThis);
