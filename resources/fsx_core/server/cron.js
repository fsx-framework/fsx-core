// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * The scheduler behind FSX.cron. Loads before server/platform.js, which wires
 * it to the SDK's export.
 *
 * A job is a five-field cron expression (`minute hour day month weekday`,
 * with `*`, lists, ranges, steps and month and weekday names), a daily
 * `{ at = 'HH:MM' }` or `{ every = seconds }`, in the server's local time.
 * One timer serves every job of every resource. It sleeps until the
 * earliest due job but at most MAX_SLEEP_MS, then reads the wall clock
 * again, so a clock change or a daylight-saving shift moves the next run
 * instead of skipping or doubling it. A run that was missed (a hitch, a
 * suspended host) runs once, late; runs are never caught up in a burst.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(function (root) {
  const MINUTE = 60000;
  const MAX_SLEEP_MS = 60000;
  const MAX_EVERY_S = 7 * 24 * 3600;
  const MAX_JOBS = 1024;
  const MAX_JOBS_PER_OWNER = 64;
  /** The furthest a cron expression's next run is searched. */
  const HORIZON_MS = 366 * 24 * 3600 * 1000;
  const MONTHS = ['jan', 'feb', 'mar', 'apr', 'may', 'jun', 'jul', 'aug', 'sep', 'oct', 'nov', 'dec'];
  const DAYS = ['sun', 'mon', 'tue', 'wed', 'thu', 'fri', 'sat'];
  const FIELDS = Object.freeze([
    { lo: 0, hi: 59 },
    { lo: 0, hi: 23 },
    { lo: 1, hi: 31 },
    { lo: 1, hi: 12, names: MONTHS, base: 1 },
    { lo: 0, hi: 7, names: DAYS, base: 0 },
  ]);

  const err = (code, message, retry) => ({ code, message, retry });
  const invalid = (message) => ({ error: err('INVALID_ARGUMENT', message, 'fix') });

  function value(text, f) {
    const lower = text.toLowerCase();
    if (f.names && f.names.includes(lower)) return f.names.indexOf(lower) + f.base;
    return /^\d{1,2}$/.test(text) ? Number(text) : NaN;
  }

  /** One cron field as a Set of values, or null. */
  function field(text, f) {
    const out = new Set();
    for (const part of text.split(',')) {
      const m = /^(\*|[A-Za-z0-9]+(?:-[A-Za-z0-9]+)?)(?:\/(\d{1,2}))?$/.exec(part);
      if (!m) return null;
      const step = m[2] === undefined ? 1 : Number(m[2]);
      let lo = f.lo;
      let hi = f.hi;
      if (m[1] !== '*') {
        const [a, b] = m[1].split('-');
        lo = value(a, f);
        hi = b === undefined ? (m[2] === undefined ? lo : f.hi) : value(b, f);
      }
      if (!(step >= 1) || !Number.isInteger(lo) || !Number.isInteger(hi) || lo < f.lo || hi > f.hi || lo > hi) return null;
      for (let v = lo; v <= hi; v += step) out.add(v);
    }
    return out;
  }

  /** A checked schedule: `{ kind, ... }`, or `{ error }`. */
  function parse(spec) {
    if (typeof spec === 'string') {
      const parts = spec.trim().split(/\s+/);
      if (parts.length !== 5) return invalid('a cron expression has five fields: minute hour day month weekday');
      const sets = parts.map((p, i) => field(p, FIELDS[i]));
      if (sets.some((s) => s === null)) return invalid('a cron field is not valid');
      if (sets[4].has(7)) sets[4].add(0);
      return { kind: 'cron', sets, anyDay: parts[2] === '*', anyWeekday: parts[4] === '*' };
    }
    if (spec && typeof spec === 'object' && !Array.isArray(spec)) {
      const keys = Object.keys(spec);
      if (keys.length === 1 && typeof spec.at === 'string') {
        const m = /^([01]?\d|2[0-3]):([0-5]\d)$/.exec(spec.at);
        if (!m) return invalid('at must be HH:MM');
        return { kind: 'cron', sets: [new Set([Number(m[2])]), new Set([Number(m[1])]), null, null, null], anyDay: true, anyWeekday: true };
      }
      if (keys.length === 1 && keys[0] === 'every') {
        const s = spec.every;
        if (typeof s !== 'number' || !Number.isFinite(s) || s < 1 || s > MAX_EVERY_S) return invalid('every must be 1 to 604800 seconds');
        return { kind: 'every', ms: Math.round(s * 1000) };
      }
    }
    return invalid('the schedule must be a cron expression, { at = "HH:MM" } or { every = seconds }');
  }

  const has = (set, v) => set === null || set.has(v);

  function dayMatches(s, d) {
    const dom = has(s.sets[2], d.getDate());
    const dow = has(s.sets[4], d.getDay());
    // Standard cron: with both restricted, either one matches.
    if (!s.anyDay && !s.anyWeekday) return dom || dow;
    return dom && dow;
  }

  /** The first minute strictly after `from` that matches, or null. */
  function nextCron(s, from) {
    const d = new Date(Math.floor(from / MINUTE) * MINUTE + MINUTE);
    const end = from + HORIZON_MS;
    while (d.getTime() <= end) {
      if (!has(s.sets[3], d.getMonth() + 1)) {
        d.setMonth(d.getMonth() + 1, 1);
        d.setHours(0, 0, 0, 0);
      } else if (!dayMatches(s, d)) {
        d.setDate(d.getDate() + 1);
        d.setHours(0, 0, 0, 0);
      } else if (!has(s.sets[1], d.getHours())) {
        d.setHours(d.getHours() + 1, 0, 0, 0);
      } else if (!has(s.sets[0], d.getMinutes())) {
        d.setTime(d.getTime() + MINUTE);
      } else {
        return d.getTime();
      }
    }
    return null;
  }

  /** The next run of a parsed schedule after `from` (ms), or null. */
  function next(s, from, last) {
    if (s.kind === 'every') {
      const due = (last === undefined ? from : last) + s.ms;
      return due > from ? due : from + s.ms;
    }
    return nextCron(s, from);
  }

  /**
   * deps: `now()` wall-clock ms, `timers` { setTimeout, clearTimeout },
   * `run(owner, fn, info)` calls a job (errors are the caller's to
   * catch), `mark(event, fields)`.
   */
  function create(d) {
    // id -> { id, owner, schedule, fn, due }
    const jobs = new Map();
    let seq = 0;
    let timer = null;
    // The latest wall-clock time any due was computed from. A cron job's
    // due is the first matching minute after the time it was computed
    // from, so it can only move earlier once the clock reads an earlier
    // minute than that: a clock set back. Only then is every cron job
    // planned again (`recheck` forces it on every tick).
    let latest = -Infinity;
    const recheck = d.recheck === true;

    function arm() {
      if (timer !== null) d.timers.clearTimeout(timer);
      timer = null;
      let earliest = Infinity;
      for (const j of jobs.values()) if (j.due < earliest) earliest = j.due;
      if (earliest === Infinity) return;
      const wait = Math.max(0, Math.min(MAX_SLEEP_MS, earliest - d.now()));
      timer = d.timers.setTimeout(tick, wait);
    }

    function tick() {
      timer = null;
      const now = d.now();
      if (recheck || Math.floor(now / MINUTE) < Math.floor(latest / MINUTE)) {
        // The clock went back: plan again from now rather than wait it out.
        for (const j of jobs.values()) {
          if (j.schedule.kind !== 'cron') continue;
          const planned = nextCron(j.schedule, now);
          if (planned !== null && planned < j.due && j.due - now > MINUTE) j.due = planned;
        }
      }
      latest = Math.max(latest, now);
      // Only due jobs run; a later plan never makes another job due.
      const ready = [];
      for (const j of jobs.values()) if (j.due <= now) ready.push(j);
      for (const j of ready.sort((a, b) => a.due - b.due || a.id - b.id)) {
        if (!jobs.has(j.id)) continue;
        const due = j.due;
        const following = next(j.schedule, now, j.schedule.kind === 'every' ? due : undefined);
        if (following === null) jobs.delete(j.id);
        else j.due = following;
        try {
          d.run(j.owner, j.fn, { id: j.id, due, at: now });
        } catch {
          d.mark('cron.failed', { resource: j.owner, id: j.id });
        }
      }
      arm();
    }

    /** Schedule `fn` for `owner`: `[id, null]` or `[null, err]`. */
    function add(owner, spec, fn) {
      if (typeof fn !== 'function') return [null, err('INVALID_ARGUMENT', 'fn must be a function', 'fix')];
      const schedule = parse(spec);
      if (schedule.error) return [null, schedule.error];
      let own = 0;
      for (const j of jobs.values()) if (j.owner === owner) own++;
      if (own >= MAX_JOBS_PER_OWNER || jobs.size >= MAX_JOBS) return [null, err('OVERLOADED', 'too many scheduled jobs', 'backoff')];
      const at = d.now();
      const due = next(schedule, at);
      if (due === null) return [null, err('INVALID_ARGUMENT', 'that cron expression never runs within a year', 'fix')];
      latest = Math.max(latest, at);
      const id = ++seq;
      jobs.set(id, { id, owner, schedule, fn, due });
      arm();
      return [id, null];
    }

    /** Cancel `owner`'s job `id`. Idempotent. */
    function cancel(owner, id) {
      const j = jobs.get(id);
      if (!j || j.owner !== owner) return false;
      jobs.delete(id);
      arm();
      return true;
    }

    /** A resource stopped: its jobs go. */
    function dropOwner(owner) {
      let any = false;
      for (const [id, j] of jobs) {
        if (j.owner === owner) {
          jobs.delete(id);
          any = true;
        }
      }
      if (any) arm();
    }

    return Object.freeze({
      add,
      cancel,
      dropOwner,
      size: () => jobs.size,
      due: (id) => (jobs.has(id) ? jobs.get(id).due : null),
      armed: () => timer !== null,
    });
  }

  const api = Object.freeze({ MAX_SLEEP_MS, MAX_JOBS_PER_OWNER, parse, next, create });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXCron = api;
})(globalThis);
