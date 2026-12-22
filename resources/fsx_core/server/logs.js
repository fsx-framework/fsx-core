// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * Discord log sinks. Loads before server/extensions.js, which feeds it the
 * core's `audit` frames and the adapter's own staff and connection events.
 *
 * Each category with a valid webhook (`fsx_log_webhook_<category>`, an
 * https URL on a Discord host under /api/webhooks/) has one bounded queue
 * and at most one request in flight. A request carries up to ten embeds
 * and is paced by a token bucket (burst 5, then one every 2 s, Discord's
 * 30 per minute). A 429 pauses the queue for its retry-after and sends the
 * same batch again; a network failure or 5xx is retried with backoff three
 * times; a refused webhook (401, 403, 404) turns its category off. When a
 * queue is full the oldest entry is dropped and counted. Nothing here ever
 * waits on Discord or throws into gameplay, and the URL is never logged.
 *
 * Every text is redacted before it leaves: external identifiers
 * (`license:...`, `discord:...`, ...) and IP addresses are replaced,
 * markdown is escaped and mentions are disabled.
 *
 * Script logs (`FSX.log`): a resource posts `fields` to any category with a
 * webhook, a built-in one or a custom one (1-32 of a-z 0-9 _, starting with a
 * letter) whose ConVar is read at its first use. The fields are copied to at
 * most MAX_SCRIPT_FIELDS names of 64 characters and values of 512, at most
 * MAX_SCRIPT_TEXT characters in all, and every embed names the resource. Each
 * resource has its own token bucket (SCRIPT_BURST, then one every
 * SCRIPT_REFILL_MS), charged before anything else; at most MAX_CUSTOM custom
 * categories are ever looked up.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(function (root) {
  const CATEGORIES = Object.freeze(['money', 'moderation', 'items', 'vehicles', 'staff']);
  const HOSTS = new Set(['discord.com', 'discordapp.com', 'ptb.discord.com', 'canary.discord.com']);
  const KINDS = new Set(['license', 'license2', 'steam', 'discord', 'fivem', 'xbl', 'live', 'ip']);
  const COLORS = Object.freeze({ money: 0x2e9e5b, moderation: 0xc0392b, items: 0x2d7dd2, vehicles: 0x8e6bbf, staff: 0xd4a017 });
  const SCRIPT_COLOR = 0x7f8c8d;
  const CATEGORY = /^[a-z][a-z0-9_]{0,31}$/;
  const MAX_SCRIPT_FIELDS = 20;
  const MAX_SCRIPT_NAME = 64;
  const MAX_SCRIPT_VALUE = 512;
  const MAX_SCRIPT_TEXT = 4096;
  const SCRIPT_BURST = 10;
  const SCRIPT_REFILL_MS = 1000;
  /** Custom categories whose ConVar is ever read; others are refused. */
  const MAX_CUSTOM = 64;
  const MAX_QUEUE = 100;
  const MAX_EMBEDS = 10;
  const BURST = 5;
  const REFILL_MS = 2000;
  const ATTEMPTS = 3;
  const MIN_PAUSE_MS = 1000;
  const MAX_PAUSE_MS = 60000;
  /** Drop counts are reported at most this often per category. */
  const REPORT_MS = 60000;
  const isIP = (() => {
    try {
      return require('node:net').isIP;
    } catch {
      return () => 0;
    }
  })();

  /** Whether `url` is a Discord webhook URL this module will post to. */
  function validUrl(url) {
    if (typeof url !== 'string' || url.length > 512) return false;
    try {
      const u = new URL(url);
      return u.protocol === 'https:' && HOSTS.has(u.hostname) && u.port === ''
        && u.username === '' && u.password === '' && u.pathname.startsWith('/api/webhooks/');
    } catch {
      return false;
    }
  }

  function redactWord(word) {
    const colon = word.indexOf(':');
    if (colon > 0 && colon < word.length - 1 && KINDS.has(word.slice(0, colon).toLowerCase())) {
      return `${word.slice(0, colon).toLowerCase()}:redacted`;
    }
    const bare = word.replace(/^[^A-Za-z0-9:.[]+|[^A-Za-z0-9:.\]]+$/g, '');
    const host = bare.replace(/^\[(.*)\](?::\d+)?$/, '$1').replace(/^(\d+\.\d+\.\d+\.\d+):\d+$/, '$1');
    return isIP(bare) || isIP(host) ? 'redacted' : word;
  }

  /** Text with identifiers and addresses redacted, control characters spaced. */
  function redact(text) {
    return String(text)
      .replace(/[\u0000-\u001f\u007f-\u009f\u2028\u2029]/g, ' ')
      .split(/(\s+)/)
      .map((w) => (/\s/.test(w) || w === '' ? w : redactWord(w)))
      .join('');
  }

  /** Redacted, markdown-escaped and cut to `max` characters. */
  function clean(text, max) {
    const escaped = redact(text).replace(/[\\`*_~|<>[\]()#@]/g, '\\$&');
    const chars = [...escaped];
    return chars.length <= max ? escaped : `${chars.slice(0, max - 1).join('')}…`;
  }

  /** Each line cleaned, the whole cut to `max` characters, or `-`. */
  function cleanLines(text, max) {
    const joined = String(text).split('\n').map((l) => clean(l, max)).join('\n');
    const chars = [...joined];
    const out = chars.length <= max ? joined : `${chars.slice(0, max - 1).join('')}…`;
    return out.trim() === '' ? '-' : out;
  }

  /** `key: value` lines of a summary object, or `-`; cleaned by `embed`. */
  function lines(obj) {
    const out = [];
    if (obj && typeof obj === 'object') {
      for (const [k, v] of Object.entries(obj)) out.push(`${k}: ${v}`);
    }
    return out.length > 0 ? out.join('\n') : '-';
  }

  /** An embed for one entry: a title, fields of [name, value] and a time. */
  function embed(category, title, fields, now) {
    return {
      title: clean(title, 256),
      color: COLORS[category] || SCRIPT_COLOR,
      fields: fields.slice(0, 25).map(([name, value, inline]) => ({
        name: clean(name, 256),
        value: cleanLines(value, 1024),
        inline: Boolean(inline),
      })),
      footer: { text: `fsx ${category}` },
      timestamp: new Date(now).toISOString(),
    };
  }

  /** Plain text of a script value: scalars as written, tables as JSON. */
  function scriptText(v) {
    if (typeof v === 'string') return v;
    if (typeof v === 'number' || typeof v === 'boolean') return String(v);
    try {
      const text = JSON.stringify(v);
      return typeof text === 'string' ? text : '';
    } catch {
      return '';
    }
  }

  const cut = (text, max) => [...text].slice(0, max).join('');

  /**
   * A script's `fields` as `[name, value]` pairs in name order, bounded, or
   * null when `fields` is not a table. A string `title` becomes the title.
   */
  function scriptFields(fields) {
    if (fields === null || typeof fields !== 'object') return null;
    if (Array.isArray(fields)) return fields.length === 0 ? { title: null, pairs: [] } : null;
    let title = null;
    let budget = MAX_SCRIPT_TEXT;
    const pairs = [];
    for (const name of Object.keys(fields).sort()) {
      if (name === 'title' && typeof fields.title === 'string') {
        title = cut(fields.title, 128);
        continue;
      }
      const n = cut(name, MAX_SCRIPT_NAME);
      const room = budget - [...n].length;
      if (pairs.length === MAX_SCRIPT_FIELDS || room <= 0) break;
      const v = cut(scriptText(fields[name]), Math.min(MAX_SCRIPT_VALUE, room));
      budget = room - [...v].length;
      pairs.push([n, v]);
    }
    return { title, pairs };
  }

  /**
   * deps: `webhook(category)` returns the configured URL or ''; `post(url,
   * body, cb(status, headers, text))` sends one request and calls back
   * once (status 0 for a network failure); `now()` in ms; `timers`
   * { setTimeout, clearTimeout }; `mark(event, fields)`.
   */
  function create(d) {
    // category -> queue state, for categories with a valid webhook
    const queues = new Map();
    // custom categories whose ConVar was read: absent or invalid ones too
    const looked = new Set(CATEGORIES);
    // resource -> { tokens, at } for script logs
    const buckets = new Map();

    function open(category) {
      const url = d.webhook(category);
      if (!url) return;
      if (!validUrl(url)) {
        d.mark('logs.webhook_invalid', { category });
        return;
      }
      queues.set(category, {
        url, items: [], busy: false, timer: null, pausedUntil: 0,
        tokens: BURST, at: d.now(), dropped: 0, reported: 0, off: false,
      });
    }
    for (const category of CATEGORIES) open(category);

    function report(category, q) {
      const now = d.now();
      if (q.dropped > 0 && now - q.reported >= REPORT_MS) {
        d.mark('logs.dropped', { category, count: q.dropped });
        q.dropped = 0;
        q.reported = now;
      }
    }

    function wake(category, q, ms) {
      if (q.timer !== null || q.off) return;
      q.timer = d.timers.setTimeout(() => {
        q.timer = null;
        pump(category, q);
      }, Math.max(0, ms));
      if (q.timer && typeof q.timer.unref === 'function') q.timer.unref();
    }

    function pump(category, q) {
      if (q.busy || q.off || q.items.length === 0) return;
      const now = d.now();
      if (now < q.pausedUntil) return wake(category, q, q.pausedUntil - now);
      q.tokens = Math.min(BURST, q.tokens + (now - q.at) / REFILL_MS);
      q.at = now;
      if (q.tokens < 1) return wake(category, q, Math.ceil((1 - q.tokens) * REFILL_MS));
      q.tokens -= 1;
      send(category, q, q.items.splice(0, MAX_EMBEDS));
    }

    function send(category, q, batch) {
      q.busy = true;
      const body = JSON.stringify({ embeds: batch.map((b) => b.embed), allowed_mentions: { parse: [] } });
      let answered = false;
      const done = (status, headers, text) => {
        if (answered) return;
        answered = true;
        q.busy = false;
        settle(category, q, batch, status, headers || {}, text || '');
      };
      try {
        d.post(q.url, body, done);
      } catch {
        done(0, {}, '');
      }
    }

    function retryAfterMs(headers, text) {
      let seconds = NaN;
      try {
        const v = JSON.parse(text);
        if (v && typeof v.retry_after === 'number') seconds = v.retry_after;
      } catch {
        // fall back to the header
      }
      if (!Number.isFinite(seconds)) seconds = Number(headers['retry-after']);
      const ms = Number.isFinite(seconds) ? Math.ceil(seconds * 1000) : MIN_PAUSE_MS;
      return Math.min(MAX_PAUSE_MS, Math.max(MIN_PAUSE_MS, ms));
    }

    /** Put a failed batch back in front, dropping entries out of attempts. */
    function again(q, batch, limit) {
      const keep = batch.filter((b) => b.attempts + 1 < limit).map((b) => ({ ...b, attempts: b.attempts + 1 }));
      q.dropped += batch.length - keep.length;
      q.items.unshift(...keep);
      while (q.items.length > MAX_QUEUE) {
        q.items.pop();
        q.dropped++;
      }
    }

    function settle(category, q, batch, status, headers, text) {
      if (status === 429) {
        // Rate limited: wait as asked; a 429 is not the payload's fault.
        q.pausedUntil = d.now() + retryAfterMs(headers, text);
        again(q, batch, ATTEMPTS * 2);
      } else if (status === 401 || status === 403 || status === 404) {
        q.off = true;
        q.items = [];
        d.mark('logs.webhook_refused', { category, status });
        return;
      } else if (status === 0 || status >= 500) {
        const failures = batch.reduce((n, b) => Math.max(n, b.attempts), 0);
        q.pausedUntil = d.now() + REFILL_MS * 2 ** failures;
        again(q, batch, ATTEMPTS);
      } else if (status < 200 || status >= 300) {
        // Discord refused this payload: retrying cannot help.
        q.dropped += batch.length;
        d.mark('logs.refused', { category, status });
      }
      report(category, q);
      pump(category, q);
    }

    /** Queue one embed for `category`. Never blocks; false if not sent. */
    function post(category, title, fields) {
      const q = queues.get(category);
      if (!q || q.off) return false;
      if (q.items.length >= MAX_QUEUE) {
        q.items.shift();
        q.dropped++;
        report(category, q);
      }
      q.items.push({ embed: embed(category, title, fields, d.now()), attempts: 0 });
      pump(category, q);
      return true;
    }

    /** A core `audit` frame, `actor` the label of who acted. */
    function audit(entry, actor) {
      return post(entry.category, entry.method, [
        ['Actor', actor, true],
        ['Resource', entry.resource, true],
        ['Sequence', entry.sequence, true],
        ['Result', lines(entry.summary && entry.summary.result)],
        ['Input', lines(entry.summary && entry.summary.input)],
      ]);
    }

    /**
     * `resource` logs `fields` to `category`: `[queued, null]`, `[false,
     * null]` without a webhook, or `[false, err]`.
     */
    function script(resource, category, fields) {
      if (typeof category !== 'string' || !CATEGORY.test(category)) {
        return [false, { code: 'INVALID_ARGUMENT', message: 'category must be 1-32 of a-z 0-9 _, starting with a letter', retry: 'fix' }];
      }
      const parsed = scriptFields(fields);
      if (!parsed) return [false, { code: 'INVALID_ARGUMENT', message: 'fields must be a table', retry: 'fix' }];
      const now = d.now();
      const b = buckets.get(resource) || { tokens: SCRIPT_BURST, at: now };
      b.tokens = Math.min(SCRIPT_BURST, b.tokens + (now - b.at) / SCRIPT_REFILL_MS);
      b.at = now;
      buckets.set(resource, b);
      if (b.tokens < 1) {
        return [false, { code: 'OVERLOADED', message: 'too many logs from this resource', retry: 'backoff', retryAfterMs: Math.ceil((1 - b.tokens) * SCRIPT_REFILL_MS) }];
      }
      b.tokens -= 1;
      if (!looked.has(category)) {
        if (looked.size >= CATEGORIES.length + MAX_CUSTOM) return [false, null];
        looked.add(category);
        open(category);
      }
      const q = queues.get(category);
      if (!q || q.off) return [false, null];
      const rows = [['Resource', resource, true], ...parsed.pairs.map(([n, v]) => [n, v, v.length <= 40])];
      return [post(category, parsed.title || category, rows), null];
    }

    return Object.freeze({
      post,
      audit,
      script,
      forget: (resource) => { buckets.delete(resource); },
      enabled: (category) => (category === undefined ? queues.size > 0 : queues.has(category)),
      queued: (category) => (queues.has(category) ? queues.get(category).items.length : 0),
    });
  }

  /** One POST with Node's https, answered once on the game thread. */
  function httpsPost(url, body, cb) {
    const https = require('node:https');
    const answer = (status, headers, text) => setImmediate(() => cb(status, headers, text));
    let req;
    try {
      req = https.request(url, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(body) },
        timeout: 5000,
      }, (res) => {
        let text = '';
        res.setEncoding('utf8');
        res.on('data', (chunk) => { if (text.length < 4096) text += chunk; });
        res.on('end', () => answer(res.statusCode || 0, res.headers, text));
        res.on('error', () => answer(0, {}, ''));
      });
    } catch {
      answer(0, {}, '');
      return;
    }
    req.on('timeout', () => req.destroy(new Error('timeout')));
    req.on('error', () => answer(0, {}, ''));
    req.end(body);
  }

  const api = Object.freeze({
    CATEGORIES, MAX_QUEUE, MAX_EMBEDS, BURST, REFILL_MS, ATTEMPTS, SCRIPT_BURST, SCRIPT_REFILL_MS, MAX_SCRIPT_FIELDS,
    MAX_SCRIPT_VALUE, MAX_SCRIPT_TEXT, MAX_CUSTOM, validUrl, redact, clean, scriptFields, create, httpsPost,
  });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXLogs = api;
})(globalThis);
