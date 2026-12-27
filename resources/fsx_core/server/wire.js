// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * FSX wire format for the adapter link (wire 1.0): strict JSON,
 * length-prefixed framing and validation of every frame the core sends. Loads
 * before server/link.js, which builds the connection on it.
 *
 * Pure functions only: no socket, timer or FiveM native. It runs inside
 * FXServer's embedded Node 22 and in standalone Node 22. Its names
 * stay inside this function; `globalThis.FSXWire` is internal to the resource
 * and `FSXLink` republishes it.
 */
(function (root) {
  const WIRE_VERSION = '1.0';
  const ALPN = 'fsx/1';
  const LIMITS = Object.freeze({ maxFrame: 65536, maxDepth: 8, maxEntries: 128, maxInt: 2147483647 });
  /** For frames of the core: a stored value is two levels deeper in an answer than in its request. */
  const ANSWER = Object.freeze({ ...LIMITS, maxDepth: 10 });
  const RETRY = new Set(['fix', 'never', 'refresh', 'backoff', 'resolve', 'operator']);
  const MAX_LIST = 16;
  const MAX_MESSAGE = 256;
  const MAX_SEQUENCE = 9223372036854775807n;
  /** Changed stashes and drops in one `containers` frame. */
  const MAX_CONTAINERS = 32;
  /** Changed vehicles in one `vehicles` frame, as containers. */
  const MAX_VEHICLES = 32;
  /** A position component's bound: 20,000 m in centimetres. */
  const MAX_POSITION_CM = 2000000;
  /**
   * What an adapter may ask for in `hello` `accepts`: the welcome's `adapter`
   * settings object and `audit` frames, `money.changed` events in `money`
   * frames (`moneyChanges`).
   */
  const ACCEPTS = Object.freeze(['adapter', 'audit', 'moneyChanges']);
  /** The own-player fields `[adapter] client_fields` may name. */
  const CLIENT_FIELDS = Object.freeze(['profile', 'job', 'groups', 'balance', 'accounts', 'status', 'session', 'inventory', 'licenses']);
  /** Scalars per summarized object and characters per text. */
  const MAX_SUMMARY = 8;
  const MAX_SUMMARY_TEXT = 64;
  /** Events in one `money` frame. */
  const MAX_MONEY_EVENTS = 32;
  /** The core's largest amount of minor units (fsx-types MAX_AMOUNT). */
  const MAX_AMOUNT = 9000000000000n;
  const INVOICE_STATUS = new Set(['open', 'paid', 'cancelled']);
  /** Events in one `identity` frame. */
  const MAX_IDENTITY_EVENTS = 32;
  const LICENSE_STATUS = new Set(['active', 'suspended', 'revoked']);
  const LICENSE_ID = /^[a-z][a-z0-9_]{0,31}$/;
  /** The other side of a `money.changed` posting. */
  const COUNTERPARTY = new Set(['character', 'self', 'group', 'merchant', 'issuance', 'sink', 'account']);
  /** A `money.changed` holder: exactly one of these keys. */
  const HOLDERS = Object.freeze(['characterId', 'groupId', 'accountId']);
  /** A ledger reason: a money reason or an operator's printable text (1-120 bytes). */
  const MAX_REASON_BYTES = 120;
  const MAX_INVOICE_LABEL = 64;
  /** The largest grade (fsx-domain Grade). */
  const MAX_GRADE = 255;
  const MAX_I64 = 9223372036854775807n;

  // ------------------------------------------------------------ strict JSON

  class JsonError extends Error {
    constructor(kind) {
      super(kind);
      this.kind = kind;
    }
  }

  const utf8 = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true });

  function parseObject(bytes, limits = ANSWER) {
    let text;
    try {
      text = utf8.decode(bytes);
    } catch {
      throw new JsonError('utf8');
    }
    const parser = new Parser(text, limits);
    parser.space();
    if (parser.text[parser.i] !== '{') throw new JsonError(parser.i < text.length ? 'not_object' : 'syntax');
    const value = parser.value(0);
    parser.space();
    if (parser.i !== text.length) throw new JsonError('syntax');
    return value;
  }

  class Parser {
    constructor(text, limits) {
      this.text = text;
      this.i = 0;
      this.limits = limits;
    }

    space() {
      const t = this.text;
      while (this.i < t.length) {
        const c = t.charCodeAt(this.i);
        if (c !== 0x20 && c !== 0x09 && c !== 0x0a && c !== 0x0d) break;
        this.i++;
      }
    }

    expect(ch) {
      if (this.text[this.i] !== ch) throw new JsonError('syntax');
      this.i++;
    }

    // Depth counts like the Rust core: a container at counter depth d has
    // wire depth d + 1.
    enter(depth) {
      if (depth + 1 > this.limits.maxDepth) throw new JsonError('depth');
    }

    value(depth) {
      const c = this.text[this.i];
      if (c === '{') return this.object(depth);
      if (c === '[') return this.array(depth);
      if (c === '"') return this.string();
      if (c === 't') return this.literal('true', true);
      if (c === 'f') return this.literal('false', false);
      if (c === 'n') return this.literal('null', null);
      if (c === '-' || (c >= '0' && c <= '9')) return this.number();
      throw new JsonError('syntax');
    }

    literal(word, value) {
      if (this.text.startsWith(word, this.i)) {
        this.i += word.length;
        return value;
      }
      throw new JsonError('syntax');
    }

    number() {
      const t = this.text;
      const start = this.i;
      if (t[this.i] === '-') throw new JsonError('number');
      if (t[this.i] === '0') {
        this.i++;
      } else {
        while (this.i < t.length && t[this.i] >= '0' && t[this.i] <= '9') this.i++;
      }
      const c = t[this.i];
      if (c === '.' || c === 'e' || c === 'E') throw new JsonError('number');
      if (c >= '0' && c <= '9') throw new JsonError('syntax'); // leading zero
      const digits = t.slice(start, this.i);
      if (digits.length > 10 || Number(digits) > this.limits.maxInt) throw new JsonError('number');
      return Number(digits);
    }

    hex4() {
      const s = this.text.slice(this.i, this.i + 4);
      if (!/^[0-9a-fA-F]{4}$/.test(s)) throw new JsonError('syntax');
      this.i += 4;
      return parseInt(s, 16);
    }

    string() {
      const t = this.text;
      this.i++; // opening quote
      let out = '';
      let run = this.i;
      for (;;) {
        if (this.i >= t.length) throw new JsonError('syntax');
        const c = t.charCodeAt(this.i);
        if (c === 0x22) {
          out += t.slice(run, this.i);
          this.i++;
          return out;
        }
        if (c < 0x20) throw new JsonError('syntax');
        if (c !== 0x5c) {
          this.i++;
          continue;
        }
        out += t.slice(run, this.i);
        this.i++;
        const e = t[this.i++];
        switch (e) {
          case '"': out += '"'; break;
          case '\\': out += '\\'; break;
          case '/': out += '/'; break;
          case 'b': out += '\b'; break;
          case 'f': out += '\f'; break;
          case 'n': out += '\n'; break;
          case 'r': out += '\r'; break;
          case 't': out += '\t'; break;
          case 'u': {
            const unit = this.hex4();
            if (unit >= 0xdc00 && unit <= 0xdfff) throw new JsonError('syntax');
            if (unit >= 0xd800 && unit <= 0xdbff) {
              if (t[this.i] !== '\\' || t[this.i + 1] !== 'u') throw new JsonError('syntax');
              this.i += 2;
              const low = this.hex4();
              if (low < 0xdc00 || low > 0xdfff) throw new JsonError('syntax');
              out += String.fromCharCode(unit, low);
            } else {
              out += String.fromCharCode(unit);
            }
            break;
          }
          default:
            throw new JsonError('syntax');
        }
        run = this.i;
      }
    }

    array(depth) {
      this.enter(depth);
      this.i++;
      const items = [];
      this.space();
      if (this.text[this.i] === ']') {
        this.i++;
        return items;
      }
      for (;;) {
        this.space();
        if (items.length === this.limits.maxEntries) throw new JsonError('entries');
        items.push(this.value(depth + 1));
        this.space();
        if (this.text[this.i] === ',') {
          this.i++;
          continue;
        }
        this.expect(']');
        return items;
      }
    }

    object(depth) {
      this.enter(depth);
      this.i++;
      const obj = {};
      let count = 0;
      this.space();
      if (this.text[this.i] === '}') {
        this.i++;
        return obj;
      }
      for (;;) {
        this.space();
        if (this.text[this.i] !== '"') throw new JsonError('syntax');
        const key = this.string();
        if (count === this.limits.maxEntries) throw new JsonError('entries');
        if (Object.hasOwn(obj, key)) throw new JsonError('duplicate_key');
        this.space();
        this.expect(':');
        this.space();
        const value = this.value(depth + 1);
        // defineProperty keeps "__proto__" an ordinary own key.
        Object.defineProperty(obj, key, { value, writable: true, enumerable: true, configurable: true });
        count++;
        this.space();
        if (this.text[this.i] === ',') {
          this.i++;
          continue;
        }
        this.expect('}');
        return obj;
      }
    }
  }

  /** Reject outbound values the core would refuse, before they reach the wire. */
  function checkOutbound(value, depth = 0, limits = LIMITS) {
    if (value === null || typeof value === 'boolean') return;
    if (typeof value === 'string') {
      if (!value.isWellFormed()) throw new JsonError('surrogate');
      return;
    }
    if (typeof value === 'number') {
      if (!Number.isInteger(value) || value < 0 || value > limits.maxInt || Object.is(value, -0)) {
        throw new JsonError('number');
      }
      return;
    }
    if (typeof value !== 'object') throw new JsonError('type');
    if (depth + 1 > limits.maxDepth) throw new JsonError('depth');
    const items = Array.isArray(value) ? value : Object.values(value);
    if (items.length > limits.maxEntries) throw new JsonError('entries');
    if (!Array.isArray(value)) {
      for (const key of Object.keys(value)) if (!key.isWellFormed()) throw new JsonError('surrogate');
    }
    for (const item of items) checkOutbound(item, depth + 1, limits);
  }

  // ------------------------------------------------------------ framing

  class FrameError extends Error {
    constructor(code) {
      super(code);
      this.code = code;
    }
  }

  class FrameDecoder {
    constructor(maxFrame) {
      this.max = maxFrame;
      this.header = new Uint8Array(4);
      this.headerLen = 0;
      this.body = null;
      this.filled = 0;
      this.completed = 0;
    }

    tighten(maxFrame) {
      this.max = Math.min(this.max, maxFrame);
    }

    get midFrame() {
      return this.headerLen > 0;
    }

    push(chunk, out) {
      let off = 0;
      while (off < chunk.length) {
        if (this.body === null) {
          const take = Math.min(4 - this.headerLen, chunk.length - off);
          this.header.set(chunk.subarray(off, off + take), this.headerLen);
          this.headerLen += take;
          off += take;
          if (this.headerLen === 4) {
            const len = ((this.header[0] << 24) >>> 0) + (this.header[1] << 16) + (this.header[2] << 8) + this.header[3];
            if (len === 0) throw new FrameError('ZERO_LENGTH');
            if (len > this.max) throw new FrameError('TOO_LARGE');
            this.body = new Uint8Array(len);
            this.filled = 0;
          }
        } else {
          const take = Math.min(this.body.length - this.filled, chunk.length - off);
          this.body.set(chunk.subarray(off, off + take), this.filled);
          this.filled += take;
          off += take;
          if (this.filled === this.body.length) {
            out.push(this.body);
            this.body = null;
            this.headerLen = 0;
            this.completed++;
          }
        }
      }
    }
  }

  function encodeFrame(message, maxFrame) {
    const payload = Buffer.from(JSON.stringify(message), 'utf8');
    if (payload.length === 0) throw new FrameError('ZERO_LENGTH');
    if (payload.length > maxFrame) throw new FrameError('TOO_LARGE');
    const frame = Buffer.allocUnsafe(payload.length + 4);
    frame.writeUInt32BE(payload.length, 0);
    payload.copy(frame, 4);
    return frame;
  }

  // ------------------------------------------------------------ validation

  class WireError extends Error {
    constructor(field) {
      super(field);
      this.field = field;
    }
  }

  const isToken = (s) => typeof s === 'string' && /^[A-Za-z0-9_-]{1,64}$/.test(s);
  const isInt = (n) => Number.isInteger(n) && n >= 0 && n <= LIMITS.maxInt;
  const isCode = (s) => typeof s === 'string' && /^[A-Z][A-Z0-9_]{0,63}$/.test(s);
  const isMessage = (s) => typeof s === 'string' && s.length <= MAX_MESSAGE;
  const isLowerHex = (s, n) => typeof s === 'string' && s.length === n && /^[0-9a-f]+$/.test(s);
  const isObject = (v) => v !== null && typeof v === 'object' && !Array.isArray(v);
  const isOperationId = (s) => typeof s === 'string' && /^op\.[0-9a-f]{32}\.[0-9a-f]{32}$/.test(s);
  const MIN_FRAME = 4096;

  function isSequence(s) {
    if (typeof s !== 'string' || !/^[1-9][0-9]{0,18}$/.test(s)) return false;
    return BigInt(s) <= MAX_SEQUENCE;
  }

  function isDataVersion(s) {
    if (typeof s !== 'string' || !/^(0|[1-9][0-9]{0,19})$/.test(s)) return false;
    return BigInt(s) <= MAX_SEQUENCE;
  }

  // A select's sync ID is its request ID; a repair's is `r` and a decimal.
  const isSyncId = (s) => isSequence(s) || (typeof s === 'string' && s[0] === 'r' && isSequence(s.slice(1)));

  /** A stash ID follows the catalog key rule; a drop ID is random hex. */
  const isStashId = (s) => typeof s === 'string' && /^[a-z][a-z0-9._-]{0,47}$/.test(s);
  const isDropId = (s) => typeof s === 'string' && /^drop_[0-9a-f]{16}$/.test(s);
  /** A vehicle container is its trunk or glovebox. */
  const isVehiclePart = (s) => s === 'trunk' || s === 'glovebox';
  /** Where a vehicle is: `garage:<id>`, `impound` or `out`. */
  const isStored = (s) => typeof s === 'string' && /^(garage:[a-z0-9_]{1,32}|impound|out)$/.test(s);
  /** A group's catalog key: as a stash ID. */
  const isGroupId = isStashId;

  /** Minor units as a canonical non-negative decimal string within MAX_AMOUNT. */
  function isMinor(s) {
    return typeof s === 'string' && /^(0|[1-9][0-9]{0,12})$/.test(s) && BigInt(s) <= MAX_AMOUNT;
  }

  /**
   * Signed minor units as a canonical decimal string within i64: no '+',
   * no leading zero and never "-0" (`delta` and `balance`).
   */
  function isSignedMinor(s) {
    if (typeof s !== 'string' || !/^(0|-?[1-9][0-9]{0,18})$/.test(s)) return false;
    const n = BigInt(s);
    return n <= MAX_I64 && n >= -MAX_I64 - 1n;
  }

  /** An account kind: 1-32 of a-z 0-9 _, starting with a letter. */
  const isKind = (s) => typeof s === 'string' && /^[a-z][a-z0-9_]{0,31}$/.test(s);
  /** A joint account's ID: `acc` and its creation sequence. */
  const isAccountId = (s) => typeof s === 'string' && /^acc[1-9][0-9]{0,18}$/.test(s);
  /** A plate: 1-8 capitals, digits or inner spaces. */
  const isPlate = (s) => typeof s === 'string' && /^[A-Z0-9](?:[A-Z0-9 ]{0,6}[A-Z0-9])?$/.test(s);
  /** A grade, 0 to 255. */
  const isGrade = (n) => isInt(n) && n <= MAX_GRADE;

  /** The label of a resource's invoice: 1 to 64 printable characters. */
  function isInvoiceLabel(s) {
    if (typeof s !== 'string' || /[\u0000-\u001f\u007f-\u009f"\\]/.test(s)) return false;
    const n = [...s].length;
    return n >= 1 && n <= MAX_INVOICE_LABEL;
  }

  /** A ledger reason: 1-120 bytes of text without control characters. */
  function isLedgerReason(s) {
    if (typeof s !== 'string' || s.length === 0 || /[\u0000-\u001f\u007f-\u009f]/.test(s)) return false;
    return new TextEncoder().encode(s).length <= MAX_REASON_BYTES;
  }

  /** Unix milliseconds as a canonical non-negative decimal string within i64. */
  function isMillis(s) {
    return s === '0' || isSequence(s);
  }

  // ------------------------------------------------------------ positions

  /**
   * Whole centimetres from a canonical position component: metres with an
   * optional '-', no leading zero, at most two fraction digits without a
   * trailing zero, never "-0", within 20,000 m. null otherwise.
   */
  function centimetres(s) {
    if (typeof s !== 'string') return null;
    const m = /^(-?)(0|[1-9][0-9]{0,4})(?:\.([0-9]?[1-9]))?$/.exec(s);
    if (!m) return null;
    const fraction = m[3] === undefined ? 0 : Number(m[3]) * (m[3].length === 1 ? 10 : 1);
    const cm = Number(m[2]) * 100 + fraction;
    if (cm > MAX_POSITION_CM || (m[1] === '-' && cm === 0)) return null;
    return m[1] === '-' ? -cm : cm;
  }

  /** The canonical wire form of a whole number of centimetres. */
  function formatCentimetres(cm) {
    const sign = cm < 0 ? '-' : '';
    const abs = Math.abs(cm);
    const whole = Math.floor(abs / 100);
    const cents = abs % 100;
    if (cents === 0) return `${sign}${whole}`;
    if (cents % 10 === 0) return `${sign}${whole}.${cents / 10}`;
    return `${sign}${whole}.${String(cents).padStart(2, '0')}`;
  }

  /**
   * One position component for the wire: a finite number of metres within
   * 20,000, rounded to the centimetre half away from zero, as the core
   * rounds it, in canonical form; null for anything else. Wire 1.0 carries
   * only non-negative integers as numbers, so positions travel as strings.
   */
  function positionToWire(metres) {
    if (typeof metres !== 'number' || !Number.isFinite(metres) || Math.abs(metres) > 20000) return null;
    const cm = Math.sign(metres) * Math.round(Math.abs(metres) * 100);
    return formatCentimetres(cm === 0 ? 0 : cm); // never "-0"
  }

  /** Metres as a number from a canonical position component, or null. */
  function positionFromWire(s) {
    const cm = centimetres(s);
    return cm === null ? null : cm / 100;
  }

  /** One update of a `changes` frame. Its values are checked by the adapter. */
  function validateUpdate(u) {
    if (!isObject(u)) throw new WireError('updates');
    const keys = ['sessionId', 'generation', 'baseRev', 'rev', 'set', 'remove'];
    fields(u, keys, keys);
    if (!isToken(u.sessionId) || !isInt(u.generation)) throw new WireError('updates');
    if (!isSequence(u.baseRev) || !isSequence(u.rev) || !isObject(u.set)) throw new WireError('updates');
    if (!Array.isArray(u.remove) || u.remove.length > MAX_LIST || !u.remove.every(isToken)) throw new WireError('updates');
  }

  function fields(obj, allowed, required) {
    for (const key of Object.keys(obj)) if (!allowed.includes(key)) throw new WireError('unknown field');
    for (const key of required) if (!Object.hasOwn(obj, key)) throw new WireError(key);
  }

  function tokenList(list, field) {
    if (!Array.isArray(list) || list.length > MAX_LIST) throw new WireError(field);
    const seen = new Set();
    for (const item of list) {
      if (!isToken(item) || seen.has(item)) throw new WireError(field);
      seen.add(item);
    }
    return list;
  }

  /** `{x, y, z}`, each a canonical position component. */
  function validatePosition(p) {
    if (!isObject(p)) throw new WireError('position');
    fields(p, ['x', 'y', 'z'], ['x', 'y', 'z']);
    for (const axis of ['x', 'y', 'z']) if (centimetres(p[axis]) === null) throw new WireError('position');
  }

  /**
   * One changed stash, drop or vehicle part of a `containers` frame
   *: its reference, its version and
   * whether it is closed; a drop that has just opened also carries its
   * position and bucket, which come together.
   */
  function validateContainer(c) {
    if (!isObject(c)) throw new WireError('containers');
    fields(c, ['container', 'version', 'closed', 'position', 'bucket'], ['container', 'version', 'closed']);
    const ref = c.container;
    if (!isObject(ref)) throw new WireError('container');
    if (ref.kind === 'stash') {
      fields(ref, ['kind', 'id', 'characterId', 'resource'], ['kind', 'id']);
      if (!isStashId(ref.id)) throw new WireError('container.id');
      if (Object.hasOwn(ref, 'characterId') && !isToken(ref.characterId)) throw new WireError('container.characterId');
      if (Object.hasOwn(ref, 'resource') && !isToken(ref.resource)) throw new WireError('container.resource');
    } else if (ref.kind === 'drop') {
      fields(ref, ['kind', 'id'], ['kind', 'id']);
      if (!isDropId(ref.id)) throw new WireError('container.id');
    } else if (ref.kind === 'vehicle') {
      fields(ref, ['kind', 'id', 'part'], ['kind', 'id', 'part']);
      if (!isToken(ref.id)) throw new WireError('container.id');
      if (!isVehiclePart(ref.part)) throw new WireError('container.part');
    } else {
      throw new WireError('container.kind');
    }
    if (!isSequence(c.version)) throw new WireError('version');
    if (typeof c.closed !== 'boolean') throw new WireError('closed');
    const opened = Object.hasOwn(c, 'position');
    if (opened !== Object.hasOwn(c, 'bucket')) throw new WireError('position');
    if (opened) {
      if (ref.kind !== 'drop') throw new WireError('position');
      validatePosition(c.position);
      if (!isInt(c.bucket)) throw new WireError('bucket');
    }
  }

  /**
   * One changed vehicle of a `vehicles` frame: its ID, version, where it is,
   * its owner and owner kind and its plate; a group owner's `minGrade`, and
   * `deregistered` only as `true`.
   */
  function validateVehicle(v) {
    if (!isObject(v)) throw new WireError('vehicles');
    const keys = ['vehicleId', 'version', 'stored', 'owner', 'ownerKind', 'plate'];
    fields(v, [...keys, 'minGrade', 'deregistered'], keys);
    if (!isToken(v.vehicleId)) throw new WireError('vehicleId');
    if (!isSequence(v.version)) throw new WireError('version');
    if (!isStored(v.stored)) throw new WireError('stored');
    if (v.ownerKind === 'character') {
      if (!isToken(v.owner)) throw new WireError('owner');
      if (Object.hasOwn(v, 'minGrade')) throw new WireError('minGrade');
    } else if (v.ownerKind === 'group') {
      if (!isGroupId(v.owner)) throw new WireError('owner');
      if (!isGrade(v.minGrade)) throw new WireError('minGrade');
    } else {
      throw new WireError('ownerKind');
    }
    if (!isPlate(v.plate)) throw new WireError('plate');
    if (Object.hasOwn(v, 'deregistered') && v.deregistered !== true) throw new WireError('deregistered');
  }

  /**
   * One summarized object of an `audit` frame: at most MAX_SUMMARY keys of
   * 1-32 `A-Za-z0-9_.`, each a bounded text, a boolean or a wire integer.
   */
  function validateSummaryPart(part, field) {
    if (!isObject(part)) throw new WireError(field);
    const keys = Object.keys(part);
    if (keys.length > MAX_SUMMARY) throw new WireError(field);
    for (const k of keys) {
      const v = part[k];
      if (!/^[A-Za-z0-9_.]{1,32}$/.test(k)) throw new WireError(field);
      const text = typeof v === 'string' && [...v].length <= MAX_SUMMARY_TEXT;
      if (!text && typeof v !== 'boolean' && !isInt(v)) throw new WireError(field);
    }
  }

  /**
   * A committed operation's summary for the log sinks, sent after its result
   * and only to an adapter that accepted `audit`.
   */
  function validateAudit(obj, base) {
    const required = [...base, 'category', 'method', 'resource', 'actor', 'sequence', 'summary'];
    fields(obj, [...required, 'sessionId'], required);
    if (typeof obj.category !== 'string' || !/^[a-z][a-z0-9_]{0,31}$/.test(obj.category)) throw new WireError('category');
    if (typeof obj.method !== 'string' || !/^[A-Za-z][A-Za-z0-9_.]{0,63}$/.test(obj.method)) throw new WireError('method');
    if (!isToken(obj.resource)) throw new WireError('resource');
    if (obj.actor === 'character') {
      if (!isToken(obj.sessionId)) throw new WireError('sessionId');
    } else if (obj.actor !== 'resource' || Object.hasOwn(obj, 'sessionId')) {
      throw new WireError('actor');
    }
    if (!isSequence(obj.sequence)) throw new WireError('sequence');
    if (!isObject(obj.summary)) throw new WireError('summary');
    fields(obj.summary, ['result', 'input'], ['result', 'input']);
    validateSummaryPart(obj.summary.result, 'summary.result');
    validateSummaryPart(obj.summary.input, 'summary.input');
    return obj;
  }

  /** What the adapter needs to answer simple changes itself. */
  function validateQuick(q) {
    if (!isObject(q)) throw new WireError('adapter.quick');
    fields(q, ['perSecond', 'burst', 'resource', 'floors', 'defaultKind', 'currency'], ['perSecond', 'burst', 'resource']);
    if (!isObject(q.resource)) throw new WireError('adapter.quick.resource');
    fields(q.resource, ['perSecond', 'burst'], ['perSecond', 'burst']);
    if (![q, q.resource].every((r) => isInt(r.perSecond) && isInt(r.burst))) throw new WireError('adapter.quick');
    if (!Object.hasOwn(q, 'floors')) return;
    if (!isObject(q.floors) || !Object.entries(q.floors).every(([k, v]) => isKind(k) && isSignedMinor(v))) throw new WireError('adapter.quick.floors');
    if (!Object.hasOwn(q.floors, q.defaultKind)) throw new WireError('adapter.quick.defaultKind');
    if (typeof q.currency !== 'string' || !/^[A-Z0-9_]{1,16}$/.test(q.currency)) throw new WireError('adapter.quick.currency');
  }

  /** The welcome's `adapter` settings. */
  function validateSettings(obj) {
    if (!isObject(obj)) throw new WireError('adapter');
    const keys = ['clientFields', 'acePrincipals', 'banCheck', 'banCheckFailOpen', 'moderationCheck'];
    fields(obj, [...keys, 'quick'], keys);
    if (Object.hasOwn(obj, 'quick')) validateQuick(obj.quick);
    const list = obj.clientFields;
    if (!Array.isArray(list) || list.length > CLIENT_FIELDS.length
      || list.some((f, i) => !CLIENT_FIELDS.includes(f) || list.indexOf(f) !== i)) {
      throw new WireError('adapter.clientFields');
    }
    for (const k of keys.slice(1)) if (typeof obj[k] !== 'boolean') throw new WireError(`adapter.${k}`);
  }

  /**
   * One event of a `money` frame: a payroll payment, an invoice that was
   * created, paid or cancelled, or one holder's posting (`money.changed`,
   * signed `delta` and `balance`). IDs are opaque tokens; money and times are
   * canonical decimal strings. Whether the adapter asked for `money.changed`
   * is checked by server/link.js.
   */
  function validateMoneyEvent(e) {
    if (!isObject(e)) throw new WireError('events');
    if (e.event === 'money.payroll') {
      const keys = ['event', 'characterId', 'groupId', 'grade', 'amount', 'onDuty', 'intervalStart', 'ledgerId'];
      fields(e, keys, keys);
      if (!isToken(e.characterId)) throw new WireError('characterId');
      if (!isGroupId(e.groupId)) throw new WireError('groupId');
      if (!isInt(e.grade) || e.grade > 255) throw new WireError('grade');
      if (!isMinor(e.amount)) throw new WireError('amount');
      if (typeof e.onDuty !== 'boolean') throw new WireError('onDuty');
      if (!isMillis(e.intervalStart)) throw new WireError('intervalStart');
      if (!isToken(e.ledgerId)) throw new WireError('ledgerId');
    } else if (e.event === 'invoice.changed') {
      // From a character, or from a resource with the label it chose.
      const from = Object.hasOwn(e, 'fromResource') ? ['fromResource', 'fromLabel'] : ['fromCharacterId'];
      const keys = ['event', 'invoiceId', 'status', ...from, 'toCharacterId'];
      fields(e, [...keys, 'fromGroup'], keys);
      if (!isToken(e.invoiceId)) throw new WireError('invoiceId');
      if (!INVOICE_STATUS.has(e.status)) throw new WireError('status');
      if (!isToken(e[from[0]])) throw new WireError(from[0]);
      if (from.length > 1 && !isInvoiceLabel(e.fromLabel)) throw new WireError('fromLabel');
      if (!isToken(e.toCharacterId)) throw new WireError('toCharacterId');
      if (Object.hasOwn(e, 'fromGroup') && !isGroupId(e.fromGroup)) throw new WireError('fromGroup');
    } else if (e.event === 'money.changed') {
      const keys = ['event', 'ledgerId', 'kind', 'delta', 'balance', 'reason', 'counterpartyKind'];
      fields(e, [...keys, 'actorId', ...HOLDERS], keys);
      if (!isToken(e.ledgerId)) throw new WireError('ledgerId');
      if (!isKind(e.kind)) throw new WireError('kind');
      if (!isSignedMinor(e.delta)) throw new WireError('delta');
      if (!isSignedMinor(e.balance)) throw new WireError('balance');
      if (!isLedgerReason(e.reason)) throw new WireError('reason');
      if (!COUNTERPARTY.has(e.counterpartyKind)) throw new WireError('counterpartyKind');
      if (Object.hasOwn(e, 'actorId') && !isToken(e.actorId)) throw new WireError('actorId');
      const holders = HOLDERS.filter((k) => Object.hasOwn(e, k));
      if (holders.length !== 1) throw new WireError('holder');
      const valid = { characterId: isToken, groupId: isGroupId, accountId: isAccountId }[holders[0]];
      if (!valid(e[holders[0]])) throw new WireError(holders[0]);
    } else {
      throw new WireError('event');
    }
  }

  /**
   * One event of an `identity` frame: a licence change, or a character
   * created or deleted. IDs are opaque tokens.
   */
  function validateIdentityEvent(e) {
    if (!isObject(e)) throw new WireError('events');
    if (e.event === 'license.changed') {
      const keys = ['event', 'characterId', 'licenseId', 'status', 'version'];
      fields(e, keys, keys);
      if (!isToken(e.characterId)) throw new WireError('characterId');
      if (typeof e.licenseId !== 'string' || !LICENSE_ID.test(e.licenseId)) throw new WireError('licenseId');
      if (!LICENSE_STATUS.has(e.status)) throw new WireError('status');
      if (!isSequence(e.version)) throw new WireError('version');
    } else if (e.event === 'character.created') {
      const keys = ['event', 'characterId', 'slot'];
      fields(e, keys, keys);
      if (!isToken(e.characterId)) throw new WireError('characterId');
      if (!isInt(e.slot) || e.slot < 1 || e.slot > 16) throw new WireError('slot');
    } else if (e.event === 'character.deleted') {
      const keys = ['event', 'characterId', 'hidden'];
      fields(e, keys, keys);
      if (!isToken(e.characterId)) throw new WireError('characterId');
      if (typeof e.hidden !== 'boolean') throw new WireError('hidden');
    } else {
      throw new WireError('event');
    }
  }

  /** First frame from the core: `welcome` or `refused`. */
  function validateHandshake(obj) {
    if (obj.kind === 'refused') {
      fields(obj, ['kind', 'code', 'retry', 'message'], ['kind', 'code', 'retry', 'message']);
      if (!isCode(obj.code)) throw new WireError('code');
      if (!RETRY.has(obj.retry)) throw new WireError('retry');
      if (!isMessage(obj.message)) throw new WireError('message');
      return obj;
    }
    if (obj.kind !== 'welcome') throw new WireError('kind');
    const keys = ['kind', 'world', 'v', 'epoch', 'linkId', 'era', 'enabled', 'maxFrame', 'maxInFlight'];
    fields(obj, [...keys, 'adapter'], keys);
    if (Object.hasOwn(obj, 'adapter')) validateSettings(obj.adapter);
    if (!isToken(obj.world)) throw new WireError('world');
    if (obj.v !== WIRE_VERSION) throw new WireError('v');
    if (!isToken(obj.epoch)) throw new WireError('epoch');
    if (!isToken(obj.linkId)) throw new WireError('linkId');
    if (!isLowerHex(obj.era, 32)) throw new WireError('era');
    tokenList(obj.enabled, 'enabled');
    if (!isInt(obj.maxFrame) || obj.maxFrame < MIN_FRAME) throw new WireError('maxFrame');
    if (!isInt(obj.maxInFlight) || obj.maxInFlight < 1) throw new WireError('maxInFlight');
    return obj;
  }

  function validateError(err) {
    if (!isObject(err)) throw new WireError('error');
    fields(err, ['code', 'message', 'retry', 'requestId', 'operationId', 'retryAfterMs'], ['code', 'message', 'retry']);
    if (!isCode(err.code)) throw new WireError('error.code');
    if (!isMessage(err.message)) throw new WireError('error.message');
    if (!RETRY.has(err.retry)) throw new WireError('error.retry');
    if (Object.hasOwn(err, 'requestId') && !isSequence(err.requestId)) throw new WireError('error.requestId');
    if (Object.hasOwn(err, 'operationId') && !isOperationId(err.operationId)) throw new WireError('error.operationId');
    if (Object.hasOwn(err, 'retryAfterMs') && !isInt(err.retryAfterMs)) throw new WireError('error.retryAfterMs');
  }

  /** Any frame after `welcome`, checked against this link's identity. */
  function validateLinkFrame(obj, epoch, linkId) {
    if (obj.v !== WIRE_VERSION) throw new WireError('v');
    if (obj.epoch !== epoch) throw new WireError('epoch');
    if (obj.linkId !== linkId) throw new WireError('linkId');
    const base = ['v', 'kind', 'epoch', 'linkId'];
    switch (obj.kind) {
      case 'ping':
      case 'pong':
        fields(obj, [...base, 'nonce'], [...base, 'nonce']);
        if (!isToken(obj.nonce)) throw new WireError('nonce');
        return obj;
      case 'snapshot': {
        const keys = [...base, 'sessionId', 'generation', 'syncId', 'rev', 'view'];
        fields(obj, [...keys, 'isNew'], keys);
        if (Object.hasOwn(obj, 'isNew') && obj.isNew !== true) throw new WireError('isNew');
        if (!isToken(obj.sessionId)) throw new WireError('sessionId');
        if (!isInt(obj.generation)) throw new WireError('generation');
        if (!isSyncId(obj.syncId)) throw new WireError('syncId');
        // A selection starts at revision 1; a repair carries the current one.
        if (isSequence(obj.syncId) ? obj.rev !== '1' : !isSequence(obj.rev)) throw new WireError('rev');
        if (!isObject(obj.view)) throw new WireError('view');
        return obj;
      }
      case 'changes':
        fields(obj, [...base, 'updates'], [...base, 'updates']);
        if (!Array.isArray(obj.updates) || obj.updates.length === 0) throw new WireError('updates');
        for (const u of obj.updates) validateUpdate(u);
        return obj;
      case 'containers':
        fields(obj, [...base, 'containers'], [...base, 'containers']);
        if (!Array.isArray(obj.containers) || obj.containers.length === 0 || obj.containers.length > MAX_CONTAINERS) {
          throw new WireError('containers');
        }
        for (const c of obj.containers) validateContainer(c);
        return obj;
      case 'data':
        fields(obj, [...base, 'events'], [...base, 'events']);
        if (!Array.isArray(obj.events) || obj.events.length === 0 || obj.events.length > MAX_CONTAINERS) {
          throw new WireError('events');
        }
        for (const e of obj.events) {
          if (!isObject(e)) throw new WireError('events');
          // Without characterId: a world namespace.
          fields(e, ['characterId', 'namespace', 'key', 'version'], ['namespace', 'key', 'version']);
          if ((Object.hasOwn(e, 'characterId') && !isToken(e.characterId))
            || typeof e.namespace !== 'string' || !/^[a-z][a-z0-9_-]{0,63}$/.test(e.namespace)
            || typeof e.key !== 'string' || !/^[a-z0-9._-]{1,64}$/.test(e.key)
            || !isDataVersion(e.version)) throw new WireError('events');
        }
        return obj;
      case 'audit':
        return validateAudit(obj, base);
      case 'vehicles':
        fields(obj, [...base, 'vehicles'], [...base, 'vehicles']);
        if (!Array.isArray(obj.vehicles) || obj.vehicles.length === 0 || obj.vehicles.length > MAX_VEHICLES) {
          throw new WireError('vehicles');
        }
        for (const v of obj.vehicles) validateVehicle(v);
        return obj;
      case 'money':
        fields(obj, [...base, 'events'], [...base, 'events']);
        if (!Array.isArray(obj.events) || obj.events.length === 0 || obj.events.length > MAX_MONEY_EVENTS) {
          throw new WireError('events');
        }
        for (const e of obj.events) validateMoneyEvent(e);
        return obj;
      case 'identity':
        fields(obj, [...base, 'events'], [...base, 'events']);
        if (!Array.isArray(obj.events) || obj.events.length === 0 || obj.events.length > MAX_IDENTITY_EVENTS) {
          throw new WireError('events');
        }
        for (const e of obj.events) validateIdentityEvent(e);
        return obj;
      case 'draining':
        fields(obj, [...base, 'remainingMs', 'reason'], [...base, 'remainingMs', 'reason']);
        if (!isInt(obj.remainingMs)) throw new WireError('remainingMs');
        if (typeof obj.reason !== 'string' || obj.reason.length < 1 || obj.reason.length > 64) throw new WireError('reason');
        return obj;
      case 'result': {
        fields(obj, [...base, 'requestId', 'value', 'error', 'requires', 'operationId'], [...base, 'requestId']);
        if (!isSequence(obj.requestId)) throw new WireError('requestId');
        if (Object.hasOwn(obj, 'operationId') && !isOperationId(obj.operationId)) throw new WireError('operationId');
        const hasValue = Object.hasOwn(obj, 'value');
        const hasError = Object.hasOwn(obj, 'error');
        if (hasValue === hasError) throw new WireError('value');
        if (hasError) validateError(obj.error);
        if (Object.hasOwn(obj, 'requires')) {
          const r = obj.requires;
          if (!isObject(r)) throw new WireError('requires');
          fields(r, ['sessionId', 'generation', 'rev'], ['sessionId', 'generation', 'rev']);
          if (!isToken(r.sessionId) || !isInt(r.generation) || !isSequence(r.rev)) throw new WireError('requires');
        }
        return obj;
      }
      default:
        throw new WireError('kind');
    }
  }

  const PLAIN = Object.prototype;

  /** Set `out[key]` as an ordinary own property, "__proto__" included. */
  function own(out, key, value) {
    if (key === '__proto__') Object.defineProperty(out, key, { value, writable: true, enumerable: true, configurable: true });
    else out[key] = value;
  }

  /**
   * A detached copy of a JSON value, equal to `JSON.parse(JSON.stringify(v))`
   * for every value that round trip accepts, without the text in between
   * : scalars come back as they are (-0 as 0, a non-finite number as null),
   * arrays and plain objects as new ones, own enumerable keys in order.
   * Anything else, such as an object with `toJSON` or a class instance, takes
   * the round trip itself. Throws where the round trip throws (a BigInt or a
   * cycle).
   */
  function detach(v) {
    if (v === null) return null;
    switch (typeof v) {
      case 'string':
      case 'boolean':
        return v;
      case 'number':
        return Number.isFinite(v) ? v + 0 : null;
      case 'object':
        break;
      default:
        return JSON.parse(JSON.stringify(v));
    }
    if (Array.isArray(v)) {
      const out = new Array(v.length);
      for (let i = 0; i < v.length; i++) {
        const x = v[i];
        out[i] = x === undefined || typeof x === 'function' || typeof x === 'symbol' ? null : detach(x);
      }
      return out;
    }
    const proto = Object.getPrototypeOf(v);
    if ((proto !== PLAIN && proto !== null) || typeof v.toJSON === 'function') return JSON.parse(JSON.stringify(v));
    const out = {};
    for (const k of Object.keys(v)) {
      const x = v[k];
      if (x === undefined || typeof x === 'function' || typeof x === 'symbol') continue;
      own(out, k, detach(x));
    }
    return out;
  }

  const api = Object.freeze({
    WIRE_VERSION, ALPN, LIMITS, ACCEPTS, CLIENT_FIELDS, JsonError, FrameError, WireError,
    parseObject, checkOutbound, FrameDecoder, encodeFrame, detach,
    validateHandshake, validateLinkFrame, isToken, positionToWire, positionFromWire,
  });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXWire = api;
})(globalThis);
