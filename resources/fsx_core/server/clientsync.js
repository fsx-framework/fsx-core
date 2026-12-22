// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * The client SDK's own-player fields. Loads before server/extensions.js,
 * which wires it to the adapter's player lifecycle with the fields `[adapter]
 * client_fields` names.
 *
 * Each player's client receives the configured fields of its own view,
 * and nothing of anyone else's: a full set when the character is loaded
 * or its view repaired, then each committed change batch that touches a
 * configured field, and an empty set at logout or close. A client SDK
 * that starts later asks for the current set (`request`); requests are
 * coalesced per player into one answer per scheduler turn and bounded by
 * a token bucket. The load and close messages go even with no field
 * configured: they drive the client's `loaded` and `unloaded` events.
 *
 * Message `{ rev, reset, fields, set, reason? }`: `fields` names what
 * changed and `set` holds the new values of those that are present; a
 * named field absent from `set` is now nil. With `reset` the client
 * forgets every field first. `rev` is the view revision as a decimal
 * string, or null once no character is loaded, with the close `reason`
 * (`logout`, `dropped`, `fenced`, `link`) when one is known.
 *
 * `inventory` is the bag summary of the view with the bag's `version` and
 * `items` when the adapter tracks bags: `value(record, field)` supplies it.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(function (root) {
  /** The fields a client may hold of its own player. */
  const FIELDS = Object.freeze(['profile', 'job', 'groups', 'balance', 'accounts', 'status', 'session', 'inventory', 'licenses']);
  const EVENT = 'fsx_core:client';
  /** Answers to client requests: a burst, then one per second. */
  const REQUEST_BURST = 5;
  const REQUEST_REFILL_MS = 1000;

  const W = root.FSXWire
    || (typeof module === 'object' && module && typeof require === 'function' ? require('./wire.js') : null);
  // Each pushed value is a detached copy (equal to the JSON round trip,
  // without the text in between); without server/wire.js the round trip
  // itself.
  const copy = W ? W.detach : (v) => JSON.parse(JSON.stringify(v));

  /**
   * deps: `fields` (`[adapter] client_fields` from the link's settings),
   * `send(src, event, message)`,
   * `now()` in ms, `schedule(fn)` for the next scheduler turn and,
   * optionally, `value(record, field)` for a field's pushed value.
   */
  function create(d) {
    const fields = d.fields;
    const valueOf = typeof d.value === 'function'
      ? d.value
      : (record, f) => (record.view && Object.hasOwn(record.view, f) ? record.view[f] : null);
    // src -> { tokens, at } for client requests
    const buckets = new Map();
    // sources with a request answered on the next turn -> record lookup
    let asked = null;

    function push(src, message) {
      d.send(src, EVENT, message);
    }

    function values(record, names) {
      const set = {};
      for (const f of names) {
        const v = valueOf(record, f);
        if (v !== null && v !== undefined) set[f] = copy(v);
      }
      return set;
    }

    /** Every configured field of a ready view, as a reset. */
    function full(src, record) {
      push(src, { rev: String(record.rev), reset: true, fields: fields.slice(), set: values(record, fields) });
    }

    /** No character: every configured field is nil. */
    function empty(src, reason) {
      const message = { rev: null, reset: true, fields: fields.slice(), set: {} };
      if (typeof reason === 'string') message.reason = reason;
      push(src, message);
    }

    /** A committed batch changed `changed` of this player's view. */
    function changed(src, record, rev, changedFields) {
      const hit = changedFields.filter((f) => fields.includes(f));
      if (hit.length === 0) return;
      push(src, { rev: String(rev), reset: false, fields: hit, set: values(record, hit) });
    }

    function ready(record) {
      return Boolean(record && record.state === 'ready' && record.view && !record.repair);
    }

    /**
     * A client SDK asks for its player's fields. `lookup(src)` returns the
     * player record when the answer is sent. Over the bucket, nothing.
     */
    function request(src, lookup) {
      const now = d.now();
      const b = buckets.get(src) || { tokens: REQUEST_BURST, at: now };
      b.tokens = Math.min(REQUEST_BURST, b.tokens + (now - b.at) / REQUEST_REFILL_MS);
      b.at = now;
      buckets.set(src, b);
      if (b.tokens < 1) return false;
      b.tokens -= 1;
      if (asked === null) {
        asked = new Map();
        d.schedule(() => {
          const due = asked;
          asked = null;
          for (const [s, find] of due) {
            const record = find(s);
            if (ready(record)) full(s, record);
            else empty(s);
          }
        });
      }
      asked.set(src, lookup);
      return true;
    }

    /** The player left: forget its bucket. */
    function forget(src) {
      buckets.delete(src);
      if (asked) asked.delete(src);
    }

    return Object.freeze({
      fields,
      loaded: (src, record) => { if (ready(record)) full(src, record); },
      changed,
      cleared: (src, reason) => empty(src, reason),
      request,
      forget,
    });
  }

  const api = Object.freeze({ FIELDS, EVENT, REQUEST_BURST, create });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXClientSync = api;
})(globalThis);
