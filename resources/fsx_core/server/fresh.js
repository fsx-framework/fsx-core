// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * Tells scripts whether a field they read before is still current.
 * Loads before server/adapter.js.
 *
 * The Lua SDK keeps what `fsxPlayer` answered and reads one of COUNT
 * server ConVars, `fsx_view_<n>` with n = source % COUNT, before it uses it
 * again. A ConVar changes only when a view that was read since its last
 * change is no longer what was read, so a change nobody reads costs
 * nothing. 0 or a missing ConVar keeps nothing.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(function (root) {
  const COUNT = 256;
  const MAX = 2000000000;
  // What decides the answer of fsxPlayer for a player record.
  const WATCHED = ['view', 'rev', 'state', 'repair'];

  /** deps: `get(name)` reads a ConVar as a number, `set(name, text)` writes it. */
  function create({ get, set }) {
    const names = Array.from({ length: COUNT }, (_, n) => `fsx_view_${n}`);
    const values = new Array(COUNT).fill(0);
    // player record -> its source, while somebody may keep a field of it
    const read = new Map();
    // work put off until somebody looks at a view
    let late = null;

    function now() {
      if (late === null) return;
      const work = late;
      late = null;
      work();
    }

    function next(n) {
      // Go on from an earlier run of this resource: scripts outlive it.
      if (values[n] === 0) values[n] = Math.max(0, Math.floor(Number(get(names[n])) || 0));
      values[n] = values[n] >= MAX ? 1 : values[n] + 1;
      set(names[n], String(values[n]));
    }

    /** The view of `record` changed, or may not be read any more. */
    function changed(record) {
      const src = read.get(record);
      if (src === undefined) return;
      read.delete(record);
      next(src % COUNT);
    }

    return Object.freeze({
      changed,
      /**
       * Do `work` later: before a view is read or replaced, or at `now()`,
       * which whoever put it off calls soon. One at a time.
       */
      later(work) {
        now();
        late = work;
      },
      now,
      /** `record`, whose WATCHED properties report every new value. */
      watch(record) {
        for (const key of WATCHED) {
          let value = record[key];
          Object.defineProperty(record, key, {
            enumerable: true,
            get: key !== 'view' ? () => value : () => {
              if (late !== null) now();
              return value;
            },
            set(to) {
              if (key === 'view') now();
              if (to === value) return;
              value = to;
              changed(record);
            },
          });
        }
        return record;
      },
      /** A field of `record` was read. The ConVar has a value from then on. */
      reading(src, record) {
        if (read.has(record)) return;
        const n = Number(src) % COUNT;
        if (values[n] === 0) next(n);
        read.set(record, Number(src));
      },
      size: () => read.size,
    });
  }

  const api = Object.freeze({ COUNT, create });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXFresh = api;
})(globalThis);
