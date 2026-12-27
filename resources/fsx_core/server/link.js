// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * FSX adapter link (wire 1.0): the outbound connection state machine, request
 * correlation and scheduler handoff. Optional features are agreed in the
 * handshake: the hello lists them in `accepts`. The wire format (strict JSON,
 * framing, frame validation) is server/wire.js, which loads first.
 *
 * It needs Node 22 and calls no FiveM natives.
 *
 * Socket callbacks may run on the libuv thread inside FXServer. They only
 * parse, validate and append results to a bounded queue. Caller callbacks
 * run from `schedule` (the next turn on the game thread) within a per-turn
 * budget.
 */
(function (root) {
  const W = root.FSXWire
    || (typeof module === 'object' && module && typeof require === 'function' ? require('./wire.js') : null);
  if (!W) throw new Error('server/wire.js must load before server/link.js');
  const {
    WIRE_VERSION, ALPN, LIMITS, ACCEPTS, WireError, parseObject, checkOutbound, FrameDecoder, encodeFrame,
    validateHandshake, validateLinkFrame, isToken, positionToWire, positionFromWire,
  } = W;

  // ------------------------------------------------------------ link

  // After the core has authenticated itself, its rejection of our credential is
  // genuine and needs an operator. Before that, any peer could have produced
  // the error (another process on the port, clock skew), so retry slowly.
  const REJECTED_BY_CORE = /ALERT_(BAD_CERTIFICATE|UNKNOWN_CA|ACCESS_DENIED|UNSUPPORTED_CERTIFICATE|CERTIFICATE_|DECRYPT_ERROR)/;
  const UNVERIFIED_PEER = /CERT|ALTNAME|UNABLE_TO_|SELF_SIGNED|ALERT_/;

  function linkError(code, message, retry) {
    return Object.freeze({ code, message, retry });
  }

  const DEFAULTS = Object.freeze({
    host: '127.0.0.1',
    versions: [WIRE_VERSION],
    required: ['identity'],
    maxFrame: LIMITS.maxFrame,
    maxInFlight: 1024, // the core's welcome says how many it takes
    connectMs: 5000,
    frameMs: 2000,
    pingMs: 5000,
    idleMs: 15000,
    callMs: 2000,
    backoffMinMs: 250,
    backoffMaxMs: 10000,
    outboundBytes: 8 * 1024 * 1024,
    turnMessages: 64,
    turnMs: 1,
  });

  function createLink(options) {
    const o = { ...DEFAULTS, ...options };
    if (!isToken(o.world)) throw new TypeError('world must be a token');
    if (!Number.isInteger(o.port) || o.port < 1 || o.port > 65535) throw new TypeError('port must be 1-65535');
    if (o.host !== '127.0.0.1') throw new TypeError('the core listens on 127.0.0.1 only');
    for (const k of ['ca', 'cert', 'key']) if (!o[k]) throw new TypeError(`${k} is required`);
    const tls = o.tls || require('node:tls');
    const schedule = o.schedule || setImmediate;
    const timers = o.timers || { setTimeout, clearTimeout };
    const now = o.now || (() => performance.now());
    const random = o.random || Math.random;
    const logHook = o.log || (() => {});
    const onState = o.onState || (() => {});
    // Called on the game thread with each snapshot (selection or repair),
    // each atomic batch of view updates, each set of changed stashes, drops
    // and vehicle parts, each set of changed vehicles and each set of money
    // events, in stream order with results.
    const onSnapshot = o.onSnapshot || (() => {});
    const onChanges = o.onChanges || (() => {});
    const onContainers = o.onContainers || (() => {});
    const onData = o.onData || (() => {});
    // Optional additions to ask for, read at each hello (an array or a
    // function returning one): `adapter` settings in the welcome, passed
    // on in the `active` state's detail, `audit` frames, delivered to
    // `onAudit`, and `money.changed` events (`moneyChanges`) in `money`
    // frames.
    const accepting = () => {
      const list = typeof o.accepts === 'function' ? o.accepts() : o.accepts;
      return Array.isArray(list) ? ACCEPTS.filter((k) => list.includes(k)) : [];
    };
    const onAudit = o.onAudit || (() => {});
    const onVehicles = o.onVehicles || (() => {});
    const onMoney = o.onMoney || (() => {});
    // Licence changes, character creation and deletion.
    const onIdentity = o.onIdentity || (() => {});
    const serverName = o.serverName || `core.${o.world}.fsx.invalid`;
    const crypto = o.crypto || require('node:crypto');

    if (typeof tls.createSecureContext === 'function') {
      try {
        tls.createSecureContext({ ca: [o.ca], cert: o.cert, key: o.key });
      } catch (e) {
        throw new TypeError(`invalid credentials (${(e && e.code) || 'unparseable'})`);
      }
    }

    let state = 'idle';
    let socket = null;
    let authenticated = false;
    let undelivered = 0;
    let decoder = null;
    let session = null; // { epoch, linkId, era, maxFrame, maxInFlight, enabled, accepts }
    let accepts = []; // asked for in this connection's hello
    let nextRequest = 0n;
    let attempt = 0;
    let lastInbound = 0;
    let frameStarted = null;
    let connectDeadline = null;
    let pingNonce = null;
    let pings = 0;
    let timer = null;
    let reconnectTimer = null;
    let failure = null;
    const inFlight = new Map();
    const deliveries = [];
    let drainScheduled = false;
    // Opt-in delivery timing: off by default, and then each delivery costs
    // one branch. On, it records how long each delivery waited for the game
    // thread and how long it ran.
    const timing = o.profile ? createTiming() : null;
    const stats = {
      connects: 0, actives: 0, closes: 0, requests: 0, results: 0,
      localRejects: 0, deadlines: 0, uncertain: 0, unavailable: 0, lateResults: 0, hookErrors: 0,
    };

    // Everything that reaches caller code runs from `schedule` (the game
    // thread in FXServer), bounded per turn: results and both hooks.
    function enqueue(thunk) {
      if (timing) {
        const ready = now();
        deliveries.push(() => {
          const start = now();
          timing.wait.add(start - ready);
          try {
            thunk();
          } finally {
            timing.run.add(now() - start);
          }
        });
      } else {
        deliveries.push(thunk);
      }
      if (!drainScheduled) {
        drainScheduled = true;
        schedule(drain);
      }
    }

    function setState(next, detail) {
      state = next;
      const d = detail || {};
      enqueue(() => onState(next, d));
    }

    function log(event, fields) {
      enqueue(() => logHook(event, fields));
    }

    function deliver(entry, result) {
      undelivered++;
      enqueue(() => {
        undelivered--;
        entry.callback(result);
      });
    }

    function drain() {
      drainScheduled = false;
      const start = now();
      let n = 0;
      if (timing) timing.turns++;
      while (deliveries.length > 0) {
        if (n >= o.turnMessages || (n > 0 && now() - start >= o.turnMs)) {
          if (timing) timing.yields++;
          drainScheduled = true;
          schedule(drain);
          return;
        }
        const thunk = deliveries.shift();
        n++;
        try {
          thunk();
        } catch {
          stats.hookErrors++; // a throwing caller or hook cannot stall the link
        }
      }
    }

    function finish(entry, result) {
      if (entry.done) return;
      entry.done = true;
      if (entry.timer) timers.clearTimeout(entry.timer);
      deliver(entry, result);
    }

    function lost(entry) {
      if (entry.mutation) {
        stats.uncertain++;
        return { error: linkError('OUTCOME_UNKNOWN', 'link closed after sending', 'resolve') };
      }
      stats.unavailable++;
      return { error: linkError('UNAVAILABLE', 'link closed before a reply', 'backoff') };
    }

    function arm() {
      if (timer) timers.clearTimeout(timer);
      timer = null;
      if (!socket) return;
      const t = now();
      const due = [];
      if (connectDeadline !== null) due.push(connectDeadline);
      if (session) {
        due.push(lastInbound + o.idleMs);
        if (pingNonce === null) due.push(lastInbound + o.pingMs);
      }
      if (frameStarted !== null) due.push(frameStarted + o.frameMs);
      if (due.length === 0) return;
      timer = timers.setTimeout(tick, Math.max(0, Math.ceil(Math.min(...due) - t)));
    }

    function tick() {
      timer = null;
      if (!socket) return;
      const t = now();
      if (connectDeadline !== null && t >= connectDeadline) return close('handshake_timeout', false);
      if (frameStarted !== null && t >= frameStarted + o.frameMs) return close('frame_timeout', false);
      if (session) {
        if (t >= lastInbound + o.idleMs) return close('idle_timeout', false);
        if (pingNonce === null && t >= lastInbound + o.pingMs) {
          pings++;
          pingNonce = `a${pings}`;
          if (!send({ v: WIRE_VERSION, kind: 'ping', epoch: session.epoch, linkId: session.linkId, nonce: pingNonce })) return;
        }
      }
      arm();
    }

    function send(message) {
      let frame;
      try {
        frame = encodeFrame(message, session ? session.maxFrame : o.maxFrame);
      } catch {
        close('outbound_too_large', false);
        return false;
      }
      if (socket.writableLength + frame.length > o.outboundBytes) {
        close('outbound_stalled', false);
        return false;
      }
      socket.write(frame);
      return true;
    }

    function connect() {
      reconnectTimer = null;
      if (state === 'stopped' || state === 'failed') return;
      stats.connects++;
      setState('connecting');
      decoder = new FrameDecoder(o.maxFrame);
      frameStarted = null;
      pingNonce = null;
      session = null;
      connectDeadline = now() + o.connectMs;
      authenticated = false;
      let sock;
      try {
        sock = tls.connect({
        host: o.host,
        port: o.port,
        ca: [o.ca],
        cert: o.cert,
        key: o.key,
        servername: serverName,
        minVersion: 'TLSv1.3',
        maxVersion: 'TLSv1.3',
        ALPNProtocols: [ALPN],
        rejectUnauthorized: true,
        checkServerIdentity: (_host, peer) => tls.checkServerIdentity(serverName, peer),
        });
      } catch (e) {
        connectDeadline = null;
        failure = `credentials:${(e && e.code) || 'invalid'}`.slice(0, 80);
        setState('failed', { reason: failure });
        return;
      }
      socket = sock;
      sock.setNoDelay(true);
      sock.on('secureConnect', () => {
        if (sock !== socket) return;
        authenticated = true; // the core proved its identity
        if (sock.alpnProtocol !== ALPN) return close('alpn', true);
        setState('handshaking');
        accepts = accepting();
        const hello = { kind: 'hello', world: o.world, versions: o.versions, required: o.required, maxFrame: o.maxFrame };
        if (accepts.length > 0) hello.accepts = accepts;
        send(hello);
      });
      sock.on('data', (chunk) => {
        if (sock === socket) receive(chunk);
      });
      sock.on('error', (err) => {
        if (sock !== socket) return;
        const code = String((err && err.code) || 'ERROR');
        const reason = `tls:${code}`.slice(0, 80);
        if (authenticated) close(reason, REJECTED_BY_CORE.test(code));
        else close(reason, false, UNVERIFIED_PEER.test(code));
      });
      sock.on('close', () => {
        if (sock === socket) close('peer_closed', false);
      });
      arm();
    }

    function receive(chunk) {
      const frames = [];
      const wasMid = decoder.midFrame;
      const before = decoder.completed;
      try {
        decoder.push(chunk, frames);
      } catch (e) {
        log('link.violation', { reason: e.code || 'framing' });
        return close('protocol_violation', false);
      }
      if (decoder.midFrame) {
        if (!wasMid || decoder.completed > before) frameStarted = now();
      } else {
        frameStarted = null;
      }
      for (const bytes of frames) {
        if (!socket) return;
        let obj;
        try {
          obj = parseObject(bytes);
        } catch (e) {
          log('link.violation', { reason: e.kind || 'json' });
          return close('protocol_violation', false);
        }
        try {
          if (session) handleLink(validateLinkFrame(obj, session.epoch, session.linkId));
          else handleHandshake(validateHandshake(obj));
        } catch (e) {
          if (!(e instanceof WireError)) throw e;
          log('link.violation', { field: e.field });
          return close('protocol_violation', false);
        }
        if (socket) lastInbound = now();
      }
      if (socket) arm();
    }

    function handleHandshake(msg) {
      if (state !== 'handshaking') throw new WireError('kind');
      if (msg.kind === 'refused') {
        log('link.refused', { code: msg.code, retry: msg.retry, message: msg.message });
        return close(`refused:${msg.code}`, msg.retry === 'operator' || msg.retry === 'fix');
      }
      if (msg.world !== o.world) throw new WireError('world');
      if (!o.versions.includes(msg.v)) throw new WireError('v');
      if (!o.required.every((f) => msg.enabled.includes(f))) throw new WireError('enabled');
      if (msg.maxFrame > o.maxFrame) throw new WireError('maxFrame');
      // Settings only for an adapter that asked for them.
      if (Object.hasOwn(msg, 'adapter') !== accepts.includes('adapter')) throw new WireError('adapter');
      session = {
        epoch: msg.epoch,
        linkId: msg.linkId,
        era: msg.era,
        enabled: msg.enabled.slice(),
        maxFrame: msg.maxFrame,
        maxInFlight: Math.min(msg.maxInFlight, o.maxInFlight),
        accepts,
        adapter: msg.adapter ? Object.freeze({ ...msg.adapter, clientFields: Object.freeze(msg.adapter.clientFields.slice()) }) : null,
      };
      decoder.tighten(msg.maxFrame);
      connectDeadline = null;
      nextRequest = 0n;
      attempt = 0;
      stats.actives++;
      setState('active', { epoch: session.epoch, linkId: session.linkId, era: session.era, adapter: session.adapter });
    }

    function handleLink(msg) {
      switch (msg.kind) {
        case 'ping':
          send({ v: WIRE_VERSION, kind: 'pong', epoch: session.epoch, linkId: session.linkId, nonce: msg.nonce });
          return;
        case 'pong':
          if (msg.nonce !== pingNonce) throw new WireError('nonce');
          pingNonce = null;
          return;
        case 'draining':
          if (state === 'active') setState('draining', { remainingMs: msg.remainingMs, reason: msg.reason });
          return;
        case 'snapshot': {
          const snap = Object.freeze({
            sessionId: msg.sessionId,
            generation: msg.generation,
            syncId: msg.syncId,
            rev: msg.rev,
            view: msg.view,
            // Present only on a character's first selection.
            isNew: msg.isNew === true,
          });
          enqueue(() => onSnapshot(snap));
          return;
        }
        case 'changes': {
          const batch = Object.freeze({ updates: msg.updates });
          enqueue(() => onChanges(batch));
          return;
        }
        case 'containers': {
          const changed = Object.freeze({ containers: msg.containers });
          enqueue(() => onContainers(changed));
          return;
        }
        case 'data': {
          const changed = Object.freeze({ events: msg.events });
          enqueue(() => onData(changed));
          return;
        }
        case 'audit': {
          // Only an adapter that asked for it may receive one.
          if (!session.accepts.includes('audit')) throw new WireError('kind');
          const entry = {
            category: msg.category,
            method: msg.method,
            resource: msg.resource,
            actor: msg.actor,
            sequence: msg.sequence,
            summary: msg.summary,
          };
          if (msg.actor === 'character') entry.sessionId = msg.sessionId;
          const frozen = Object.freeze(entry);
          enqueue(() => onAudit(frozen));
          return;
        }
        case 'vehicles': {
          const changed = Object.freeze({ vehicles: msg.vehicles });
          enqueue(() => onVehicles(changed));
          return;
        }
        case 'money': {
          // `money.changed` only for an adapter that asked for it.
          if (!session.accepts.includes('moneyChanges') && msg.events.some((e) => e.event === 'money.changed')) {
            throw new WireError('event');
          }
          const money = Object.freeze({ events: msg.events });
          enqueue(() => onMoney(money));
          return;
        }
        case 'identity': {
          const identity = Object.freeze({ events: msg.events });
          enqueue(() => onIdentity(identity));
          return;
        }
        case 'result': {
          const entry = inFlight.get(msg.requestId);
          if (!entry) throw new WireError('requestId');
          inFlight.delete(msg.requestId);
          stats.results++;
          if (entry.done) {
            stats.lateResults++;
            return;
          }
          if (Object.hasOwn(msg, 'error')) finish(entry, { error: Object.freeze(msg.error) });
          else finish(entry, Object.hasOwn(msg, 'requires') ? { value: msg.value, requires: Object.freeze(msg.requires) } : { value: msg.value });
          return;
        }
        default:
          throw new WireError('kind');
      }
    }

    function close(reason, permanent, slow = false) {
      const sock = socket;
      if (!sock) return;
      socket = null;
      if (timer) timers.clearTimeout(timer);
      timer = null;
      connectDeadline = null;
      frameStarted = null;
      pingNonce = null;
      const wasSession = session;
      session = null;
      if (reason === 'stopped') {
        sock.end();
        timers.setTimeout(() => sock.destroy(), 1000);
      } else {
        sock.destroy();
      }
      for (const entry of inFlight.values()) finish(entry, lost(entry));
      inFlight.clear();
      stats.closes++;
      log('link.closed', { reason, permanent, linkId: wasSession ? wasSession.linkId : null });
      if (state === 'stopped') return;
      if (permanent) {
        failure = reason;
        setState('failed', { reason });
        return;
      }
      const base = slow ? o.backoffMaxMs : Math.min(o.backoffMaxMs, o.backoffMinMs * 2 ** Math.min(attempt, 16));
      attempt++;
      const delay = Math.round(base / 2 + random() * (base / 2));
      setState('backoff', { reason, delayMs: delay, unverifiedPeer: slow });
      reconnectTimer = timers.setTimeout(connect, delay);
    }

    /**
     * Send one request. Returns null when the callback will run exactly once
     * on the game scheduler, or an error object when the request was refused
     * locally (the callback is then never called).
     */
    function request(kind, payload, opts, callback) {
      if (typeof callback !== 'function') throw new TypeError('callback required');
      const reject = (code, message, retry) => {
        stats.localRejects++;
        return linkError(code, message, retry);
      };
      if (!['call', 'register', 'retire', 'bind', 'close', 'installed', 'repair', 'decided'].includes(kind)) {
        return reject('INVALID_ARGUMENT', 'unknown request kind', 'fix');
      }
      // A malformed ID would make the core close the whole link: refuse it here.
      if (payload && Object.hasOwn(payload, 'operationId') && typeof payload.operationId !== 'string') {
        return reject('INVALID_ARGUMENT', 'operationId must be a string', 'fix');
      }
      if (!socket || !session) return reject('UNAVAILABLE', 'link not active', 'backoff');
      if (state === 'draining' && (kind === 'call' || kind === 'decided')) return reject('UNAVAILABLE', 'core is draining', 'backoff');
      // Count results awaiting delivery too, so a producer outrunning the game
      // thread cannot grow the delivery queue without bound.
      if (kind !== 'decided') {
        // Changes answered earlier go first; a call never overtakes them.
        const clear = typeof o.before !== 'function' || o.before();
        if (!clear && kind === 'call') return reject('OVERLOADED', 'outbound buffer full', 'backoff');
        if (!socket || !session) return reject('UNAVAILABLE', 'link not active', 'backoff');
      }
      if (kind !== 'decided' && inFlight.size + undelivered >= session.maxInFlight) return reject('OVERLOADED', 'link in-flight limit reached', 'backoff');
      const budgetMs = Math.min(Math.floor((opts && opts.budgetMs) ?? o.callMs), o.callMs);
      if (!(budgetMs > 0)) return reject('DEADLINE_EXCEEDED', 'no time budget', 'backoff');
      const requestId = String(nextRequest + 1n);
      const message = { ...payload, v: WIRE_VERSION, kind, epoch: session.epoch, linkId: session.linkId, requestId, budgetMs };
      let frame;
      try {
        checkOutbound(message);
        frame = encodeFrame(message, session.maxFrame);
      } catch {
        return reject('INVALID_ARGUMENT', 'request cannot be encoded within wire limits', 'fix');
      }
      if (socket.writableLength + frame.length > o.outboundBytes) return reject('OVERLOADED', 'outbound buffer full', 'backoff');
      nextRequest += 1n;
      // Durable calls carry an operation ID and are treated as mutations unless
      // they are lookups, so a lost reply is reported as uncertain by default.
      const mutation = opts && Object.hasOwn(opts, 'mutation')
        ? Boolean(opts.mutation)
        : kind === 'call' && typeof payload.operationId === 'string' && payload.method !== 'operation.get';
      const entry = { callback, mutation, done: false, timer: null };
      // A change answered earlier has no deadline: it is answered by the
      // core or ends with the link.
      if (!(opts && opts.untilClosed)) entry.timer = timers.setTimeout(() => {
        entry.timer = null;
        if (entry.done) return;
        stats.deadlines++;
        const result = mutation
          ? { error: linkError('OUTCOME_UNKNOWN', 'no reply within budget', 'resolve') }
          : { error: linkError('DEADLINE_EXCEEDED', 'no reply within budget', 'backoff') };
        if (mutation) stats.uncertain++;
        finish(entry, result);
      }, budgetMs);
      inFlight.set(requestId, entry);
      stats.requests++;
      // Lets a caller correlate frames keyed by this request, such as the
      // snapshot that precedes a select's result (its syncId).
      if (opts && typeof opts.onRequestId === 'function') opts.onRequestId(requestId);
      socket.write(frame);
      return null;
    }

    /** Run `fn` and send what it requests as one write. */
    function together(fn) {
      const at = socket;
      if (!at || typeof at.cork !== 'function') return fn();
      at.cork();
      try {
        return fn();
      } finally {
        at.uncork();
      }
    }

    /**
     * Mint an operation ID in the open era announced by the core. Mint it
     * once per order, keep it with the order and reuse it for every retry.
     */
    function newOperationId() {
      if (!session) return null;
      return `op.${session.era}.${crypto.randomBytes(16).toString('hex')}`;
    }

    function start() {
      if (state !== 'idle') return;
      connect();
    }

    function stop() {
      const previous = state;
      setState('stopped');
      if (reconnectTimer) timers.clearTimeout(reconnectTimer);
      reconnectTimer = null;
      if (previous !== 'stopped') close('stopped', false);
    }

    return Object.freeze({
      start,
      stop,
      request,
      together,
      newOperationId,
      state: () => state,
      failure: () => failure,
      info: () => (session ? { ...session, inFlight: inFlight.size } : null),
      pending: () => inFlight.size + undelivered,
      stats: () => ({ ...stats }),
      // Delivery timing, or null unless created with `profile: true`.
      profile: () => (timing ? timing.snapshot() : null),
    });
  }

  /**
   * A bounded duration distribution in power-of-two microsecond buckets
   * (bucket i below 2^i µs, the last open); percentiles are bucket bounds.
   */
  function createHistogram() {
    const BUCKETS = 24;
    const buckets = new Array(BUCKETS).fill(0);
    let count = 0;
    let sum = 0;
    let max = 0;
    return {
      add(ms) {
        const us = Math.max(0, Math.floor(ms * 1000));
        const i = Math.min(BUCKETS - 1, us === 0 ? 0 : 32 - Math.clz32(us));
        buckets[i]++;
        count++;
        sum += ms;
        if (ms > max) max = ms;
      },
      snapshot() {
        const at = (p) => {
          if (count === 0) return null;
          const rank = Math.max(1, Math.ceil((count * p) / 100));
          let seen = 0;
          for (let i = 0; i < BUCKETS; i++) {
            seen += buckets[i];
            if (seen >= rank) return i === BUCKETS - 1 ? Math.round(max * 1000) : 2 ** i;
          }
          return Math.round(max * 1000);
        };
        return { count, meanUs: count ? Math.round((sum / count) * 1000) : null, p50BucketUs: at(50), p99BucketUs: at(99), maxUs: Math.round(max * 1000) };
      },
    };
  }

  function createTiming() {
    const t = {
      wait: createHistogram(),
      run: createHistogram(),
      turns: 0,
      yields: 0,
      snapshot: () => ({ wait: t.wait.snapshot(), run: t.run.snapshot(), turns: t.turns, yields: t.yields }),
    };
    return t;
  }

  const api = Object.freeze({
    WIRE_VERSION, ALPN, LIMITS, JsonError: W.JsonError, FrameError: W.FrameError, WireError,
    parseObject, checkOutbound, FrameDecoder, encodeFrame,
    validateHandshake, validateLinkFrame, createLink, positionToWire, positionFromWire,
  });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXLink = api;
})(globalThis);
