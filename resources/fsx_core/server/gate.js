// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * The connection gate. Loads before server/extensions.js, which feeds it each
 * `playerConnecting` that the adapter accepted, the link's `[adapter]`
 * settings and the gate policy from ConVars (`policy`).
 *
 * A connection passes these steps in order; the first refusal ends it:
 * 1. duplicate login: an account that already has a live player;
 * 2. allowlist: the ACE `fsx.allowlist` or a license on the ConVar list;
 * 3. the ban check (`ban_check`), as before: `moderation.check` called as
 *    fsx_core itself with the player's account identifiers (never an IP
 *    address) and the connection's hardware token digests. A banned account, or one presenting a
 *    token a ban stored (`via: 'token'`), is refused with the ban's
 *    reason, ID and end time; the staff roles of the answer are kept for
 *    the bind;
 * 4. closed (maintenance) mode: only the ACE `fsx.closed.bypass` or a
 *    staff role from the ban check passes;
 * 5. Discord: membership of a guild, and one of the listed roles when
 *    some are, through `discord(userId, cb)`. An unreachable Discord
 *    refuses, or with `failOpen` admits with a console warning.
 *
 * Until the adapter has seen a link since it started, it does not know the
 * settings: step 3 then waits for the link, at most WAIT_MS, and refuses
 * as "starting" if none comes. With the settings known and the ban check
 * on, a core that is unreachable (no link within WAIT_MS, or UNAVAILABLE,
 * DEADLINE_EXCEEDED or OVERLOADED) passes with a console warning only
 * under `ban_check_fail_open`; every other failure refuses. With the ban
 * check off, no step waits for the link. A connection is deferred only
 * when some step is on (or the settings are unknown). Each deferral step
 * waits a tick after the previous one, `done` runs exactly once, and a
 * connection still undecided after DEADLINE_MS is refused as unreachable.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(function (root) {
  /** Providers `moderation.check` reads; never `ip`. */
  const PROVIDERS = Object.freeze(['license', 'license2', 'discord', 'steam', 'fivem', 'xbl', 'live']);
  const IDENTIFIER = /^([a-z0-9]+):([A-Za-z0-9]{1,64})$/;
  const SNOWFLAKE = /^\d{5,20}$/;
  const LICENSE = /^(?:license:)?([0-9a-fA-F]{40})$/;
  const MAX_IDENTIFIERS = 32;
  /** Token digests a connection presents. */
  const MAX_TOKENS = 16;
  const DIGEST = /^[0-9a-f]{64}$/;
  /** How long a connection waits for the core link. */
  const WAIT_MS = 15000;
  /** No connection stays deferred longer than this. */
  const DEADLINE_MS = 60000;
  /** Discord's "Unknown Member": a 404 that means not in the guild. */
  const UNKNOWN_MEMBER = 10007;
  /** Staff roles of an admitted connection, kept for its bind. */
  const STAFF_TTL_MS = 5 * 60 * 1000;
  const MAX_REASON = 200;
  const TRANSIENT = new Set(['UNAVAILABLE', 'DEADLINE_EXCEEDED', 'OVERLOADED']);
  /** The ACEs the gate reads for a connecting player. */
  const ACE = Object.freeze({ allowlist: 'fsx.allowlist', bypass: 'fsx.closed.bypass' });
  const TEXT = Object.freeze({
    checking: 'Checking your access to this server...',
    starting: 'The server is starting. Try again in a moment.',
    unreachable: 'The server cannot check your access right now. Try again in a moment.',
    unverified: 'The server could not check your access. Contact the server staff.',
    duplicate: 'This account is already connected to the server. If you just left, wait a moment and try again.',
    allowlist: 'This server is allowlisted, and your account is not on the list.',
    closed: 'The server is closed for maintenance. Try again later.',
    discordLink: 'This server requires Discord. Open Discord, then start FiveM again so it can link your account.',
    discordMember: 'Join the server\'s Discord to play here.',
    discordRole: 'You need one of the required Discord roles to play here.',
    discordUnavailable: 'The server cannot check your Discord membership right now. Try again in a moment.',
  });
  /** Discord API timeout and cache bounds. */
  const DISCORD = Object.freeze({ TIMEOUT_MS: 4000, MIN_TIMEOUT_MS: 1000, MAX_TIMEOUT_MS: 15000, CACHE_MS: 5 * 60 * 1000, MAX_CACHE: 5000 });

  /** The account identifiers of a player, as `moderation.check` takes them. */
  function identifiers(list) {
    const out = [];
    for (const id of Array.isArray(list) ? list : []) {
      const m = typeof id === 'string' ? IDENTIFIER.exec(id) : null;
      if (m && PROVIDERS.includes(m[1]) && !out.includes(id)) out.push(id);
      if (out.length === MAX_IDENTIFIERS) break;
    }
    return out;
  }

  /** A connection's token digests as `moderation.check` takes them. */
  function tokens(list) {
    const out = [];
    for (const t of Array.isArray(list) ? list : []) {
      if (typeof t === 'string' && DIGEST.test(t) && !out.includes(t)) out.push(t);
      if (out.length === MAX_TOKENS) break;
    }
    return out;
  }

  /** The Discord user ID among a player's identifiers, or null. */
  function discordId(list) {
    for (const id of Array.isArray(list) ? list : []) {
      if (typeof id === 'string' && id.startsWith('discord:') && SNOWFLAKE.test(id.slice(8))) return id.slice(8);
    }
    return null;
  }

  /** Plain one-line text of at most `max` characters. */
  function line(v, max) {
    return [...String(v === undefined || v === null ? '' : v).replace(/[\u0000-\u001f\u007f-\u009f\u2028\u2029]/g, ' ')]
      .slice(0, max).join('').trim();
  }

  /** A ban's end as `YYYY-MM-DD HH:MM UTC`, or null for a permanent one. */
  function until(ms) {
    if (typeof ms !== 'string' || !/^\d{1,16}$/.test(ms)) return null;
    const d = new Date(Number(ms));
    return Number.isNaN(d.getTime()) ? null : `${d.toISOString().slice(0, 16).replace('T', ' ')} UTC`;
  }

  /**
   * The refusal a banned player reads; a token match names the device, with
   * the ban it met.
   */
  function banText(v) {
    const end = until(v.until);
    return [
      v.via === 'token' ? 'This device is linked to an account banned from this server.' : 'You are banned from this server.',
      `Reason: ${line(v.reason, MAX_REASON) || '-'}`,
      end ? `Until: ${end}` : 'This ban is permanent.',
      `Ban ID: ${line(v.banId, 64) || '-'}`,
    ].join('\n');
  }

  const on = (v) => /^(1|true|yes|on)$/i.test(String(v || '').trim());
  const words = (v) => String(v || '').split(/[\s,;]+/).filter((w) => w !== '');

  function bounded(v, fallback, min, max) {
    const n = Number(v);
    return Number.isInteger(n) ? Math.min(max, Math.max(min, n)) : fallback;
  }

  /**
   * The gate policy from ConVars, `read(name, fallback)` returning strings.
   * Problems go to `problems`, never into the policy.
   */
  function policy(read, problems = []) {
    const licenses = new Set();
    for (const w of words(read('fsx_allowlist_licenses', ''))) {
      const m = LICENSE.exec(w);
      if (m) licenses.add(m[1].toLowerCase());
      else problems.push('fsx_allowlist_licenses holds an entry that is not a license');
    }
    const guild = String(read('fsx_discord_guild', '') || '').trim();
    const roles = words(read('fsx_discord_roles', ''));
    if (guild !== '' && !SNOWFLAKE.test(guild)) problems.push('fsx_discord_guild is not a Discord ID');
    if (roles.some((r) => !SNOWFLAKE.test(r))) problems.push('fsx_discord_roles holds an entry that is not a Discord ID');
    const token = String(read('fsx_discord_token', '') || '').trim();
    const discordOn = guild !== '';
    // A gate that is on but cannot ask Discord answers "unavailable".
    const ready = SNOWFLAKE.test(guild) && token !== '';
    if (discordOn && token === '') problems.push('fsx_discord_guild is set but fsx_discord_token is empty');
    return Object.freeze({
      duplicate: on(read('fsx_gate_duplicate', '0')),
      allowlist: Object.freeze({ on: on(read('fsx_allowlist', '0')), licenses }),
      closed: Object.freeze({ on: on(read('fsx_closed', '0')), message: line(read('fsx_closed_message', ''), MAX_REASON) }),
      discord: Object.freeze({
        on: discordOn,
        ready,
        guild,
        roles: Object.freeze(roles.filter((r) => SNOWFLAKE.test(r))),
        token,
        failOpen: on(read('fsx_discord_fail_open', '0')),
        timeoutMs: bounded(read('fsx_discord_timeout_ms', ''), DISCORD.TIMEOUT_MS, DISCORD.MIN_TIMEOUT_MS, DISCORD.MAX_TIMEOUT_MS),
        cacheMs: bounded(read('fsx_discord_cache_s', ''), DISCORD.CACHE_MS / 1000, 0, 3600) * 1000,
      }),
    });
  }

  /** The same policy with closed mode switched (fsx_close, fsx_open). */
  function withClosed(p, closed, message) {
    const text = message === undefined ? p.closed.message : line(message, MAX_REASON);
    return Object.freeze({ ...p, closed: Object.freeze({ on: closed, message: text }) });
  }

  /** Whether any step before or after the ban check is on. */
  function anyLocal(p) {
    return p.duplicate || p.allowlist.on || p.closed.on || p.discord.on;
  }

  /**
   * Guild membership with a cache and a timeout. deps: `get(userId,
   * cb(status, body))` one Discord API request; `now()`; `timers`;
   * `timeoutMs`; `cacheMs`; `mark`. `member(userId, cb)` answers
   * `{ status: 'member', roles }`, `{ status: 'absent' }` or
   * `{ status: 'unavailable', why }`, from the cache when it can.
   */
  function discordMembers(d) {
    // userId -> { result, at }
    const cache = new Map();
    // userId -> [cb]
    const flying = new Map();
    let refusedOnce = false;

    function store(userId, result) {
      if (d.cacheMs <= 0) return;
      cache.delete(userId);
      cache.set(userId, { result, at: d.now() });
      while (cache.size > DISCORD.MAX_CACHE) cache.delete(cache.keys().next().value);
    }

    function read(status, body) {
      if (status === 200) {
        try {
          const v = JSON.parse(body);
          if (v && Array.isArray(v.roles) && v.roles.every((r) => typeof r === 'string')) {
            return { status: 'member', roles: v.roles.slice() };
          }
        } catch {
          // fall through: an answer this gate cannot read
        }
        return { status: 'unavailable', why: 'unreadable' };
      }
      if (status === 404) {
        let code = null;
        try {
          code = JSON.parse(body).code;
        } catch {
          // not Discord's error shape
        }
        if (code === UNKNOWN_MEMBER) return { status: 'absent' };
        d.mark('gate.discord_not_found', { code });
        return { status: 'unavailable', why: 'not_found' };
      }
      if (status === 401 || status === 403) {
        if (!refusedOnce) {
          refusedOnce = true;
          d.mark('gate.discord_refused', { status });
        }
        return { status: 'unavailable', why: 'refused' };
      }
      return { status: 'unavailable', why: status === 429 ? 'rate_limited' : 'error' };
    }

    function member(userId, cb) {
      const hit = cache.get(userId);
      if (hit && d.now() - hit.at < d.cacheMs) return cb(hit.result);
      if (flying.has(userId)) return flying.get(userId).push(cb);
      flying.set(userId, [cb]);
      let answered = false;
      const answer = (result) => {
        if (answered) return;
        answered = true;
        d.timers.clearTimeout(timer);
        const waiters = flying.get(userId) || [];
        flying.delete(userId);
        if (result.status !== 'unavailable') store(userId, result);
        for (const w of waiters) w(result);
      };
      const timer = d.timers.setTimeout(() => answer({ status: 'unavailable', why: 'timeout' }), d.timeoutMs);
      try {
        d.get(userId, (status, body) => answer(read(status, body)));
      } catch {
        answer({ status: 'unavailable', why: 'error' });
      }
      return undefined;
    }

    return Object.freeze({ member, cached: () => cache.size });
  }

  /**
   * deps: `settings()` the last `[adapter]` settings or null; `active()`
   * whether the link is up; `check(identifiers, cb(value, err), tokens)`
   * sends `moderation.check` and returns a local refusal or null; `policy()`
   * the gate policy (see `policy`); `ace(temp, name)` whether a
   * connecting player holds an ACE; `live(license)` whether that account
   * has a live player; `discord(userId, cb(result))` (see
   * `discordMembers`); `mark(event, fields)`; `log(category, title,
   * fields)` posts to a log sink; `timers` { setTimeout, clearTimeout };
   * `now()` in ms. Optional: `holding()` whether the connection queue is on,
   * and `hold(job, release(reason))` hands an admitted connection to it (true
   * when it took it).
   */
  function create(d) {
    const waiting = new Set();
    // license -> { roles, at }
    const staff = new Map();
    const current = () => (typeof d.policy === 'function' ? d.policy() : null);

    function later(fn) {
      d.timers.setTimeout(fn, 0);
    }

    function finish(job, reason) {
      if (job.done) return;
      job.done = true;
      waiting.delete(job);
      if (job.timer !== null) d.timers.clearTimeout(job.timer);
      if (job.deadline !== null) d.timers.clearTimeout(job.deadline);
      later(() => {
        try {
          if (reason) job.deferrals.done(reason);
          else job.deferrals.done();
        } catch {
          d.mark('gate.deferral_failed', {});
        }
      });
    }

    function refuse(job, event, text) {
      d.mark(event, { source: job.temp });
      return finish(job, text);
    }

    function remember(license, roles) {
      const now = d.now();
      for (const [k, v] of staff) if (now - v.at > STAFF_TTL_MS) staff.delete(k);
      staff.set(license, { roles: Array.isArray(roles) ? roles.slice() : [], at: now });
    }

    function admit(job) {
      if (job.roles) remember(job.license, job.roles);
      // The connection queue takes it from here: no deadline.
      if (typeof d.hold === 'function') {
        if (job.deadline !== null) {
          d.timers.clearTimeout(job.deadline);
          job.deadline = null;
        }
        if (d.hold(job, (reason) => finish(job, reason || null))) return undefined;
      }
      return finish(job, null);
    }

    /** Steps 1 and 2: decided from this server alone. */
    function local(job, p) {
      if (!p) return null;
      if (p.duplicate && d.live(job.license)) return ['gate.duplicate', TEXT.duplicate];
      if (p.allowlist.on && !p.allowlist.licenses.has(job.license) && !d.ace(job.temp, ACE.allowlist)) {
        return ['gate.allowlist', TEXT.allowlist];
      }
      return null;
    }

    /** Steps 4 and 5, once the ban check passed or was off. */
    function afterBan(job) {
      if (job.done) return undefined;
      const p = current();
      if (p && p.closed.on && !(job.roles && job.roles.length > 0) && !d.ace(job.temp, ACE.bypass)) {
        return refuse(job, 'gate.closed', p.closed.message || TEXT.closed);
      }
      if (!p || !p.discord.on) return admit(job);
      if (!job.discordId) return refuse(job, 'gate.discord_unlinked', TEXT.discordLink);
      d.discord(job.discordId, (result) => later(() => discordAnswer(job, p, result)));
      return undefined;
    }

    function discordAnswer(job, p, result) {
      if (job.done) return undefined;
      if (result && result.status === 'member') {
        if (p.discord.roles.length > 0 && !p.discord.roles.some((r) => result.roles.includes(r))) {
          return refuse(job, 'gate.discord_role', TEXT.discordRole);
        }
        return admit(job);
      }
      if (result && result.status === 'absent') return refuse(job, 'gate.discord_member', TEXT.discordMember);
      const why = (result && result.why) || 'error';
      if (p.discord.failOpen) {
        d.mark('gate.discord_fail_open', { source: job.temp, why });
        d.log('moderation', 'Connection admitted without a Discord check', [['Player', job.name, true], ['Why', `Discord ${why}`, true]]);
        return admit(job);
      }
      return refuse(job, 'gate.discord_unavailable', TEXT.discordUnavailable);
    }

    function unreachable(job, s) {
      if (s.banCheckFailOpen) {
        d.mark('gate.fail_open', { source: job.temp });
        d.log('moderation', 'Connection admitted without a ban check', [['Player', job.name, true], ['Why', 'the core is unreachable', true]]);
        return afterBan(job);
      }
      d.mark('gate.unreachable', { source: job.temp });
      return finish(job, TEXT.unreachable);
    }

    function answer(job, value, error) {
      if (job.done) return undefined;
      const s = d.settings();
      if (error) {
        if (TRANSIENT.has(error.code) && s) return unreachable(job, s);
        d.mark('gate.failed', { source: job.temp, code: error.code });
        return finish(job, TEXT.unverified);
      }
      if (!value || typeof value.banned !== 'boolean') {
        d.mark('gate.failed', { source: job.temp, code: 'INVALID_ANSWER' });
        return finish(job, TEXT.unverified);
      }
      if (value.banned) {
        d.mark('gate.refused', { source: job.temp, via: value.via === 'token' ? 'token' : 'account' });
        d.log('moderation', value.via === 'token' ? 'Banned device refused' : 'Banned player refused', [
          ['Player', job.name, true],
          ['Ban', line(value.banId, 64) || '-', true],
          ['Until', until(value.until) || 'permanent', true],
          ['Reason', line(value.reason, MAX_REASON) || '-'],
        ]);
        return finish(job, banText(value));
      }
      job.roles = Array.isArray(value.staff) ? value.staff.slice() : [];
      return afterBan(job);
    }

    /** Step 3, waiting for the settings and the link when needed. */
    function banStep(job) {
      if (job.done) return undefined;
      const s = d.settings();
      if (s && !s.banCheck) return afterBan(job);
      if (!s || !d.active()) {
        if (job.timer === null) {
          waiting.add(job);
          job.timer = d.timers.setTimeout(() => {
            job.timer = null;
            waiting.delete(job);
            const known = d.settings();
            if (!known) return finish(job, TEXT.starting);
            if (!known.banCheck) return afterBan(job);
            return unreachable(job, known);
          }, WAIT_MS);
        }
        return undefined;
      }
      if (!s.banCheck) return afterBan(job);
      if (!s.moderationCheck) {
        d.mark('gate.misconfigured', {});
        return finish(job, TEXT.unverified);
      }
      let sending = true;
      const refused = d.check(job.ids, (value, error) => {
        if (sending) later(() => answer(job, value, error));
        else answer(job, value, error);
      }, job.tokens);
      sending = false;
      if (refused) later(() => answer(job, null, refused));
      return undefined;
    }

    function proceed(job) {
      if (job.done) return undefined;
      const refusal = local(job, current());
      if (refusal) return refuse(job, refusal[0], refusal[1]);
      return banStep(job);
    }

    /**
     * A connection the adapter accepted: `info` is `{ name, license,
     * deferrals, tokens? }` (token digests) and `ids` the player's
     * identifiers. Returns whether it was deferred.
     */
    function connecting(temp, info, ids) {
      const s = d.settings();
      const p = current();
      const queued = typeof d.holding === 'function' && d.holding();
      if (s && !s.banCheck && !(p && anyLocal(p)) && !queued) return false;
      const deferrals = info && info.deferrals;
      if (!deferrals || typeof deferrals.defer !== 'function' || typeof deferrals.done !== 'function') {
        d.mark('gate.no_deferrals', { source: temp });
        return false;
      }
      const job = {
        temp,
        name: line(info.name, 64),
        license: info.license,
        ids: identifiers(ids),
        tokens: tokens(info.tokens),
        discordId: discordId(ids),
        deferrals,
        done: false,
        timer: null,
        deadline: null,
        roles: null,
      };
      deferrals.defer();
      job.deadline = d.timers.setTimeout(() => {
        job.deadline = null;
        if (job.done) return;
        d.mark('gate.timeout', { source: temp });
        finish(job, TEXT.unreachable);
      }, DEADLINE_MS);
      later(() => {
        if (job.done) return;
        try {
          if (typeof deferrals.update === 'function') deferrals.update(TEXT.checking);
        } catch {
          // The message is a courtesy.
        }
        later(() => proceed(job));
      });
      return true;
    }

    /** The link is active: connections waiting for it go on now. */
    function linked() {
      for (const job of [...waiting]) {
        waiting.delete(job);
        if (job.timer !== null) {
          d.timers.clearTimeout(job.timer);
          job.timer = null;
        }
        banStep(job);
      }
    }

    /** The staff roles the gate saw for `license`, once, while fresh. */
    function takeStaff(license) {
      const v = staff.get(license);
      staff.delete(license);
      return v && d.now() - v.at <= STAFF_TTL_MS ? v.roles : null;
    }

    return Object.freeze({ connecting, linked, takeStaff, waiting: () => waiting.size });
  }

  const api = Object.freeze({
    PROVIDERS, WAIT_MS, DEADLINE_MS, TEXT, ACE, DISCORD, identifiers, tokens, discordId, banText, policy, withClosed, discordMembers, create,
  });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXGate = api;
})(globalThis);
