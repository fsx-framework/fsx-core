// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * Gameplay exports of the fsx_core adapter. Loads after server/adapter.js and
 * uses its call path, so the calling resource, its registration, the handle
 * check and callback delivery behave exactly as for the character methods.
 *
 * Durable business calls take (handle, input, operationId, cb). Each input
 * is copied field by field from the documented wire names: a caller cannot
 * smuggle extra fields, and a misspelt one arrives as a missing field that
 * the core refuses with INVALID_ARGUMENT. The core checks every grant and
 * input again; nothing here authorizes anything.
 *
 * FSX.groups.has and FSX.groups.count are local and advisory:
 * they read the caller's installed view and the ready indexes of
 * server/roster.js under `groups.read`. False and zero are answers.
 *
 * Containers: a container reference is copied as exactly `{ kind }` for the
 * bag, `{ kind, id }` for a stash or drop and `{ kind, id, part }` for a
 * vehicle's trunk or glovebox. Positions are numbers of metres for the SDK
 * and canonical decimal strings on the wire (server/wire.js); a position the
 * wire cannot carry is refused here with INVALID_ARGUMENT before anything is
 * sent. inventory.drops and inventory.catalog are resource-level reads
 * without a handle, and FSX.inventory.catalog reads every page into one
 * value.
 *
 * Unique items and vehicles: `instanceId` names a unique stack; `metadata`
 * and `props` are JSON objects and `keys` an array of character IDs, passed
 * through for the core to check. A Lua `{}` may cross the export boundary as
 * an empty array or an empty object, so an empty `metadata` or `props` goes
 * as `{}` and an empty `keys` as `[]`. Vehicle versions are decimal strings,
 * like container versions. vehicle.get is a resource-level read without a
 * handle, and each vehicle change's callback follows the `vehicle.changed`
 * notices it caused.
 *
 * Groups: `groups.members` is an actor read; the `Any` staff
 * changes, `groups.membersAny` and the world data store are
 * resource-level calls without a handle, their writes' receipts the
 * resource's own. FSX.groups.catalog and FSX.groups.countType are local:
 * the catalog the adapter cached when the resource registered
 * (server/catalog.js) and the ready indexes of server/roster.js.
 *
 * Licences, anti-cheat bans, character admin and account data: a licence
 * change with a handle is the actor's (the core checks its issuer standing);
 * with a nil handle it is the resource's. `moderation.banAny` takes a player
 * source, a handle or a `{ characterId | accountId | sessionId }` target;
 * after it commits, every joined player of the banned account is dropped with
 * the ban's text. Account data acts for a selecting or ready player's
 * account.
 *
 * Money: amounts go as given, decimal strings of minor units
 * for the core to check. Invoice calls are ordered like container calls:
 * their `invoice.changed` notices reach the handlers before the callback,
 * and so are the calls that move money, whose `money.changed` notices
 * precede their results.
 *
 * Economy, inventory and vehicle extensions: joint accounts (`accounts.*`)
 * are actor calls; `stash.define`, `stash.remove`, `money.setPayroll`,
 * `vehicle.setPlate`, `vehicle.deregister`, the vehicle lists by owner and
 * out, and `vehicle.setStored` without a handle are resource-level, their
 * receipts the resource's own. Grades and limits are integers; vehicle
 * versions decimal strings.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(() => {
  const Adapter = globalThis.FSXAdapter;

  /** Documented wire inputs per method, in wire field names. */
  const INPUTS = Object.freeze({
    'groups.assign': ['targetId', 'groupId', 'grade', 'expectedGrade'],
    'groups.remove': ['targetId', 'groupId', 'expectedGrade'],
    'groups.setPrimary': ['groupId'],
    'groups.assignAny': ['targetId', 'groupId', 'grade', 'expectedGrade', 'reason'],
    'groups.removeAny': ['targetId', 'groupId', 'expectedGrade', 'reason'],
    'groups.setPrimaryAny': ['targetId', 'groupId', 'reason'],
    'groups.members': ['groupId', 'cursor', 'name'],
    'data.getShared': ['namespace', 'keys', 'cursor'],
    'data.listShared': ['namespace', 'prefix', 'cursor'],
    'data.setShared': ['key', 'value', 'expectedVersion'],
    'money.transfer': ['toCharacterId', 'amount', 'reason', 'kind'],
    'money.move': ['from', 'to', 'amount'],
    'money.pay': ['characterId', 'kind', 'amount', 'reason'],
    'money.charge': ['characterId', 'kind', 'amount', 'reason', 'toGroup'],
    'money.groupMove': ['groupId', 'direction', 'amount'],
    'invoice.create': ['toCharacterId', 'amount', 'reason', 'fromGroup'],
    'invoice.pay': ['invoiceId'],
    'invoice.cancel': ['invoiceId'],
    // Resource-issued invoices.
    'invoice.createAny': ['toCharacterId', 'amount', 'reason', 'fromLabel', 'toGroup'],
    'invoice.cancelAny': ['invoiceId'],
    'inventory.move': ['fromSlot', 'toSlot', 'itemId', 'quantity', 'expectedVersion', 'instanceId'],
    'inventory.transfer': ['from', 'fromSlot', 'to', 'toSlot', 'itemId', 'quantity', 'fromVersion', 'toVersion', 'instanceId'],
    'inventory.drop': ['fromSlot', 'itemId', 'quantity', 'expectedVersion', 'position', 'bucket', 'instanceId'],
    'inventory.give': ['toCharacterId', 'fromSlot', 'itemId', 'quantity', 'expectedVersion', 'instanceId'],
    'inventory.use': ['slot', 'itemId', 'expectedVersion', 'instanceId'],
    'inventory.grant': ['characterId', 'itemId', 'quantity', 'metadata', 'reason'],
    'inventory.take': ['characterId', 'slot', 'itemId', 'quantity', 'expectedVersion', 'reason', 'instanceId'],
    'inventory.setMetadata': ['characterId', 'slot', 'instanceId', 'metadata', 'expectedVersion'],
    'inventory.takeItem': ['characterId', 'itemId', 'quantity', 'metadata', 'reason'],
    'inventory.setBagLimit': ['characterId', 'slotLimit', 'massLimitG'],
    'accounts.create': ['label'],
    'accounts.addMember': ['accountId', 'characterId', 'role'],
    'accounts.setRole': ['accountId', 'characterId', 'role'],
    'accounts.removeMember': ['accountId', 'characterId'],
    'accounts.deposit': ['accountId', 'amount'],
    'accounts.withdraw': ['accountId', 'amount'],
    'accounts.transfer': ['accountId', 'toCharacterId', 'toAccountId', 'toNumber', 'amount', 'reason'],
    'accounts.history': ['accountId', 'cursor'],
    'stash.define': ['stashId', 'label', 'slotLimit', 'massLimitG', 'owner'],
    'stash.remove': ['stashId'],
    'money.setPayroll': ['characterId', 'paused', 'reason'],
    'shop.purchase': ['offerId', 'offerVersion', 'quantity'],
    'status.adjust': ['statusId', 'delta', 'reason'],
    'character.setProfile': ['characterId', 'profile'],
    'character.delete': ['characterId'],
    'data.set': ['characterId', 'key', 'value', 'expectedVersion'],
    'session.setState': ['dead', 'lastStand'],
    'moderation.ban': ['target', 'reason', 'durationMinutes'],
    'moderation.unban': ['banId', 'reason'],
    'vehicle.register': ['characterId', 'groupId', 'minGrade', 'model', 'props', 'class', 'stored'],
    'vehicle.setStored': ['vehicleId', 'stored', 'expectedVersion'],
    'vehicle.setProps': ['vehicleId', 'props', 'expectedVersion'],
    'vehicle.transfer': ['vehicleId', 'toCharacterId', 'toGroupId', 'minGrade', 'expectedVersion'],
    'vehicle.setKeys': ['vehicleId', 'keys', 'expectedVersion'],
    'licenses.issue': ['characterId', 'licenseId', 'reason'],
    'licenses.suspend': ['characterId', 'licenseId', 'until', 'reason'],
    'licenses.revoke': ['characterId', 'licenseId', 'reason'],
    'licenses.list': ['characterId'],
    'licenses.check': ['characterId', 'kind', 'value', 'licenseId'],
    'moderation.banAny': ['reason', 'durationMinutes', 'evidence'],
    'character.rename': ['characterId', 'displayName', 'firstName', 'lastName', 'reason'],
    'character.forceDelete': ['characterId', 'reason'],
    'character.setSlots': ['characterId', 'slots', 'reason'],
    'data.getAccount': ['namespace', 'keys', 'cursor'],
    'data.setAccount': ['key', 'value', 'expectedVersion'],
    'vehicle.setPlate': ['vehicleId', 'plate', 'expectedVersion'],
    'vehicle.deregister': ['vehicleId', 'expectedVersion'],
    'vehicles.listByOwner': ['characterId', 'groupId', 'cursor'],
  });
  /** Container, vehicle, invoice and money calls: the callback follows the notices they caused. */
  const ORDERED = Object.freeze({ ordered: true });
  /** FSX.inventory.catalog reads at most this many pages of 16 entries. */
  const MAX_CATALOG_PAGES = 4096;

  /** Copy only the documented fields that are present. */
  function pick(input, fields) {
    const out = {};
    if (input === null || typeof input !== 'object') return out;
    for (const f of fields) {
      // Own fields only: an empty Lua table arrives as an empty array, and
      // an inherited `keys` or `values` is a function, not an input.
      if (Object.hasOwn(input, f) && input[f] !== undefined && input[f] !== null) out[f] = input[f];
    }
    return out;
  }

  // Stored data values (data.*) may hold any finite number, while the wire
  // carries only integers from 0 to 2^31 - 1. Any other number is stored as
  // the string "~<number>", and a string that would read as one gets one
  // more "~" in front.
  const NUMBER_TEXT = /^~-?\d+(?:\.\d+)?(?:e[+-]\d+)?$/;
  const MAX_WIRE_INT = 2147483647;

  /** `value` with `leaf` applied to everything that is not an array or object. */
  function mapLeaves(value, leaf) {
    if (value === null || typeof value !== 'object') return leaf(value);
    if (Array.isArray(value)) return value.map((v) => mapLeaves(v, leaf));
    return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, mapLeaves(v, leaf)]));
  }

  function storeLeaf(v) {
    if (typeof v === 'number' && Number.isFinite(v)) {
      if (Object.is(v, -0)) return 0;
      return Number.isInteger(v) && v >= 0 && v <= MAX_WIRE_INT ? v : `~${v}`;
    }
    return typeof v === 'string' && /^~+-?\d/.test(v) ? `~${v}` : v;
  }

  function readLeaf(v) {
    if (typeof v !== 'string' || v[0] !== '~') return v;
    if (NUMBER_TEXT.test(v)) return Number(v.slice(1));
    return /^~~+-?\d/.test(v) ? v.slice(1) : v;
  }

  /** The value of a data write in stored form; none deletes. */
  function storedValue(input) {
    return input && input.value !== undefined ? mapLeaves(input.value, storeLeaf) : null;
  }

  /** One page of stored values as their writers gave them. */
  function dataPage(v) {
    if (v === null || typeof v !== 'object' || !Array.isArray(v.items)) return unreadable();
    return { value: { ...v, items: v.items.map((item) => ({ ...item, value: mapLeaves(item.value, readLeaf) })) } };
  }

  /**
   * A revision or version as the canonical decimal string the wire uses:
   * Lua callers may hold it as a number.
   */
  function decimal(v) {
    return typeof v === 'number' && Number.isSafeInteger(v) && v >= 0 ? String(v) : v;
  }

  /**
   * A signed delta as the canonical signed decimal string the wire uses.
   * Lua callers pass an integer; anything else goes as given for the core
   * to refuse.
   */
  function signed(v) {
    return typeof v === 'number' && Number.isSafeInteger(v) && !Object.is(v, -0) ? String(v) : v;
  }

  /** An empty Lua table as a JSON object; anything else unchanged. */
  function object(v) {
    return Array.isArray(v) && v.length === 0 ? {} : v;
  }

  // The `model` of a vehicle's props is the game's unsigned 32-bit hash,
  // half of which lie above what the wire carries as a number. Those are
  // stored as the data store writes them, and read back as numbers.
  const isModel = (v) => Number.isInteger(v) && v > MAX_WIRE_INT && v <= 0xffffffff;

  /** A props object as the wire takes it. */
  function propsIn(v) {
    const props = object(v);
    return props !== null && typeof props === 'object' && !Array.isArray(props) && isModel(props.model)
      ? { ...props, model: storeLeaf(props.model) } : props;
  }

  /** A vehicle with its props as they were given. */
  function vehicleOut(v) {
    const model = v && v.props && typeof v.props === 'object' ? readLeaf(v.props.model) : undefined;
    return isModel(model) ? { ...v, props: { ...v.props, model } } : v;
  }

  /** The answer of a call for one vehicle. */
  const oneVehicle = (v) => ({ value: vehicleOut(v) });

  /** The answer of a call for a page of vehicles. */
  const vehiclePage = (v) => ({ value: v && Array.isArray(v.items) ? { ...v, items: v.items.map(vehicleOut) } : v });

  /** A list as a copied array; an empty Lua table as `[]`. */
  function list(v) {
    if (Array.isArray(v)) return v.slice();
    return v !== null && typeof v === 'object' && Object.keys(v).length === 0 ? [] : v;
  }

  /**
   * A durable call with its documented inputs: versions as decimal
   * strings, a delta as a signed decimal string, JSON objects and lists as
   * the wire takes them. `opts` is ORDERED for calls that cause notices.
   */
  function durable(method, opts = undefined) {
    return (handle, input, operationId, cb) => {
      const clean = pick(input, INPUTS[method]);
      if (clean.expectedVersion !== undefined) clean.expectedVersion = decimal(clean.expectedVersion);
      if (method === 'status.adjust' && clean.delta !== undefined) {
        clean.delta = signed(clean.delta);
      }
      if (clean.metadata !== undefined) clean.metadata = object(clean.metadata);
      if (clean.props !== undefined) clean.props = propsIn(clean.props);
      if (clean.keys !== undefined) clean.keys = list(clean.keys);
      return Adapter.call(method, handle, clean, operationId, cb, null, opts);
    };
  }

  function cursorInput(cursor) {
    return typeof cursor === 'string' && cursor.length > 0 ? { cursor } : {};
  }

  /**
   * A container reference as the wire takes it: exactly `{ kind }` for the
   * bag, `{ kind, id, part }` for a vehicle and `{ kind, id }` otherwise.
   * Anything else goes on unchanged for the core to refuse.
   */
  function containerRef(ref) {
    if (ref === null || typeof ref !== 'object') return ref;
    if (ref.kind === 'bag') return { kind: 'bag' };
    return pick(ref, ref.kind === 'vehicle' ? ['kind', 'id', 'part'] : ['kind', 'id']);
  }

  /** `{ x, y, z }` in metres as canonical wire strings, or null. */
  function wirePosition(p) {
    if (p === null || typeof p !== 'object') return null;
    const out = {};
    for (const axis of ['x', 'y', 'z']) {
      const s = globalThis.FSXLink.positionToWire(p[axis]);
      if (s === null) return null;
      out[axis] = s;
    }
    return out;
  }

  /** A session placement in wire form; heading is degrees to 0.01. */
  function wirePlacement(p) {
    if (p === null || typeof p !== 'object') return null;
    const position = wirePosition(p);
    const heading = globalThis.FSXLink.positionToWire(p.heading);
    return position && heading !== null ? { ...position, heading } : null;
  }

  /** A wire position `{ x, y, z }` as numbers of metres, or null. */
  function metres(p) {
    if (p === null || typeof p !== 'object') return null;
    const out = {};
    for (const axis of ['x', 'y', 'z']) {
      const m = globalThis.FSXLink.positionFromWire(p[axis]);
      if (m === null) return null;
      out[axis] = m;
    }
    return out;
  }

  /** The core answered a shape this adapter cannot read. */
  function unreadable() {
    return { error: Adapter.err('INCOMPATIBLE', 'the core sent a value this adapter cannot read', 'operator') };
  }

  /** One page of open drops, positions in metres. */
  function dropsPage(v) {
    if (v === null || typeof v !== 'object' || !Array.isArray(v.items)) return unreadable();
    const items = [];
    for (const d of v.items) {
      const position = metres(d && d.position);
      if (!position) return unreadable();
      items.push({ ...d, position });
    }
    const out = { items };
    if (typeof v.nextCursor === 'string') out.nextCursor = v.nextCursor;
    return { value: out };
  }

  /**
   * A catalog item with its status effects as numbers: the core sends one
   * that lowers a status as a signed decimal string, because a number on the
   * link is never negative. Null when an effect is neither.
   */
  function catalogItem(item) {
    const effects = item && item.use && item.use.status;
    if (effects === null || typeof effects !== 'object') return item;
    const status = {};
    for (const [id, points] of Object.entries(effects)) {
      const n = typeof points === 'string' && /^-[1-9][0-9]{0,3}$/.test(points) ? Number(points) : points;
      if (!Number.isInteger(n)) return null;
      status[id] = n;
    }
    return { ...item, use: { ...item.use, status } };
  }

  /** One catalog page: item effects as numbers, stash positions and radii in metres. */
  function catalogPage(v) {
    if (v === null || typeof v !== 'object' || typeof v.configDigest !== 'string'
      || !Array.isArray(v.items) || !Array.isArray(v.stashes)) {
      return unreadable();
    }
    const stashes = [];
    for (const s of v.stashes) {
      const radius = globalThis.FSXLink.positionFromWire(s && s.radius);
      if (radius === null) return unreadable();
      const stash = { ...s, radius };
      if (Object.hasOwn(s, 'position')) {
        stash.position = metres(s.position);
        if (!stash.position) return unreadable();
      }
      stashes.push(stash);
    }
    const items = v.items.map(catalogItem);
    if (items.includes(null)) return unreadable();
    const out = { configDigest: v.configDigest, drops: v.drops ?? null, items, stashes };
    if (typeof v.nextCursor === 'string') out.nextCursor = v.nextCursor;
    return { value: out };
  }

  /** The documented transfer fields, references and versions in wire form. */
  function transferInput(input) {
    const clean = pick(input, INPUTS['inventory.transfer']);
    for (const side of ['from', 'to']) if (clean[side] !== undefined) clean[side] = containerRef(clean[side]);
    for (const v of ['fromVersion', 'toVersion']) if (clean[v] !== undefined) clean[v] = decimal(clean[v]);
    return clean;
  }

  /**
   * A resource-level durable call: no handle; the receipt is the resource's
   * own, read with FSX.operation.get(nil, id). A version goes as a decimal
   * string.
   */
  function staff(method, opts = undefined) {
    return (input, operationId, cb) => {
      const clean = pick(input, INPUTS[method]);
      if (clean.expectedVersion !== undefined) clean.expectedVersion = decimal(clean.expectedVersion);
      if (clean.props !== undefined) clean.props = propsIn(clean.props);
      return Adapter.callResource(Adapter.consumer(), method, clean, cb, null, { ...opts, operationId });
    };
  }

  /** An ordered durable call: the actor's with a handle, the resource's own without one. */
  function either(method) {
    const [asActor, own] = [durable(method, ORDERED), staff(method, ORDERED)];
    return (handle, input, operationId, cb) => (handle === undefined || handle === null
      ? own(input, operationId, cb) : asActor(handle, input, operationId, cb));
  }

  /**
   * A licence change: with a handle, the actor's; with none, the resource's
   * own (licenses.manage). `until` may be a number of ms.
   */
  function licenseChange(method) {
    return (handle, input, operationId, cb) => {
      const clean = pick(input, INPUTS[method]);
      if (clean.until !== undefined) clean.until = decimal(clean.until);
      if (handle === undefined || handle === null) {
        return Adapter.callResource(Adapter.consumer(), method, clean, cb, null, { ...ORDERED, operationId });
      }
      return Adapter.call(method, handle, clean, operationId, cb, null, ORDERED);
    };
  }

  /**
   * A `moderation.banAny` target as the wire takes it: a player source
   * becomes its binding's `{ sessionId }`, a handle its character (ready) or
   * binding (choosing), a table exactly one of `characterId`, `accountId` or
   * `sessionId`. `[target, null]` or `[null, err]`.
   */
  function banTarget(target) {
    if (typeof target === 'number' || typeof target === 'string') {
      const record = Adapter.player(target);
      if (!record || !record.sessionId) return [null, Adapter.err('NOT_READY', 'the player is not bound to the core', 'refresh')];
      return [{ sessionId: record.sessionId }, null];
    }
    if (target !== null && typeof target === 'object' && Object.hasOwn(target, 'generation')) {
      const at = Adapter.current(target);
      if (!at) return [null, Adapter.err('STALE_SESSION', 'the handle is no longer current', 'refresh')];
      const profile = at.record.state === 'ready' && at.record.view && at.record.view.profile;
      return [profile ? { characterId: profile.characterId } : { sessionId: at.record.sessionId }, null];
    }
    const keys = ['characterId', 'accountId', 'sessionId'].filter((k) => target && typeof target[k] === 'string');
    if (keys.length !== 1) {
      return [null, Adapter.err('INVALID_ARGUMENT', 'target is a player source, a handle, or one of characterId, accountId or sessionId', 'fix')];
    }
    return [{ [keys[0]]: target[keys[0]] }, null];
  }

  /**
   * A runtime stash's owner as the wire takes it: exactly `{ characterId }`
   * or `{ groupId, minGrade?, onDuty? }`; absent, null or an empty Lua table
   * is no owner. Anything else goes on unchanged for the core to refuse.
   */
  function stashOwner(owner) {
    if (owner === null || typeof owner !== 'object') return owner;
    if (Array.isArray(owner) && owner.length === 0) return undefined;
    if (owner.characterId !== undefined && owner.characterId !== null) return { characterId: owner.characterId };
    const clean = pick(owner, ['groupId', 'minGrade', 'onDuty']);
    return Object.keys(clean).length === 0 ? undefined : clean;
  }

  /** The calling resource may read groups, or the refusal as [null, err]. */
  function groupReader() {
    const who = Adapter.consumer();
    if (who.error) return [null, who.error];
    if (who.entry.denied) return [null, Adapter.err('FORBIDDEN', 'this resource is not configured for the core', 'never')];
    if (!who.entry.registered) return [null, Adapter.err('NOT_READY', 'resource is not registered yet', 'refresh')];
    if (!FSXView.readable(who.entry.grants, 'groups')) {
      return [null, Adapter.err('FORBIDDEN', 'this resource may not read groups', 'never')];
    }
    return null;
  }

  /**
   * Every page of the item and stash definitions for a resolved consumer
   * `who`, merged into one `{ configDigest, drops, items, stashes }`. Any
   * error ends it. Also used by server/items.js.
   */
  function readCatalog(who, cb) {
    if (typeof cb !== 'function') return Adapter.err('INVALID_ARGUMENT', 'a callback is required', 'fix');
    const merged = { configDigest: null, drops: null, items: [], stashes: [] };
    let pages = 0;
    const read = (cursor) => Adapter.callResource(who, 'inventory.catalog', cursorInput(cursor), (page, error) => {
      if (error) return cb(null, error);
      pages++;
      if (pages === 1) {
        merged.configDigest = page.configDigest;
        merged.drops = page.drops;
      } else if (page.configDigest !== merged.configDigest) {
        return cb(null, Adapter.err('STALE_CURSOR', 'the configuration changed while the catalog was read; read it again', 'refresh'));
      }
      merged.items.push(...page.items);
      merged.stashes.push(...page.stashes);
      if (page.nextCursor === undefined) return cb(merged, null);
      if (pages >= MAX_CATALOG_PAGES || page.nextCursor === cursor) return cb(null, unreadable().error);
      const refused = read(page.nextCursor);
      if (refused) cb(null, refused);
      return undefined;
    }, catalogPage);
    return read(undefined);
  }


  const api = {
    /** One page of a group's members, offline ones included, for a manager actor. */
    fsxGroupsMembers(handle, input, cb) {
      return Adapter.call('groups.members', handle, pick(input, INPUTS['groups.members']), null, cb);
    },
    /** Resource-level: the same page for staff tools (groups.read_any). */
    fsxGroupsMembersAny(input, cb) {
      return Adapter.callResource(Adapter.consumer(), 'groups.membersAny', pick(input, INPUTS['groups.members']), cb);
    },
    /** Durable, resource-level staff changes on any character, each with a reason. */
    fsxGroupsAssignAny: staff('groups.assignAny'),
    fsxGroupsRemoveAny: staff('groups.removeAny'),
    fsxGroupsSetPrimaryAny: staff('groups.setPrimaryAny'),
    /** Local: the cached group catalog, under groups.read. */
    fsxGroupsCatalog() {
      const refused = groupReader();
      if (refused) return refused;
      const catalog = Adapter.catalog.get();
      if (!catalog) return [null, Adapter.err('NOT_READY', 'the group catalog is not loaded yet', 'refresh')];
      return [catalog, null];
    },
    /**
     * Local: ready players holding a group of `type`, or with `dutyOnly`
     * those on duty in a job of that type. Each player counts once.
     */
    fsxGroupsCountType(type, dutyOnly) {
      const refused = groupReader();
      if (refused) return refused;
      if (typeof type !== 'string' || !/^[a-z][a-z0-9_]{0,31}$/.test(type)) {
        return [null, Adapter.err('INVALID_ARGUMENT', 'type must be a group type key', 'fix')];
      }
      if (dutyOnly !== undefined && dutyOnly !== null && typeof dutyOnly !== 'boolean') {
        return [null, Adapter.err('INVALID_ARGUMENT', 'dutyOnly must be a boolean', 'fix')];
      }
      if (!Adapter.catalog.get()) {
        return [null, Adapter.err('NOT_READY', 'the group catalog is not loaded yet', 'refresh')];
      }
      const seen = new Set();
      for (const id of Adapter.catalog.groupsOfType(type)) {
        for (const record of Adapter.roster.list(id, dutyOnly === true)) seen.add(record);
      }
      return [seen.size, null];
    },
    /** Resource-level: named keys of a world namespace. */
    fsxDataGetShared(input, cb) {
      const clean = pick(input, INPUTS['data.getShared']);
      if (clean.keys !== undefined) clean.keys = list(clean.keys);
      return Adapter.callResource(Adapter.consumer(), 'data.getShared', clean, cb, dataPage);
    },
    /** Resource-level: a page of a world namespace's keys. */
    fsxDataListShared(input, cb) {
      return Adapter.callResource(Adapter.consumer(), 'data.listShared', pick(input, INPUTS['data.listShared']), cb);
    },
    /** Durable, resource-level: the caller's own world namespace; value nil deletes. */
    fsxDataSetShared(input, operationId, cb) {
      const clean = pick(input, INPUTS['data.setShared']);
      clean.value = storedValue(input);
      if (clean.expectedVersion !== undefined) clean.expectedVersion = decimal(clean.expectedVersion);
      return Adapter.callResource(Adapter.consumer(), 'data.setShared', clean, cb, null, { ...ORDERED, operationId });
    },
    fsxGroupsAssign: durable('groups.assign'),
    fsxGroupsRemove: durable('groups.remove'),
    fsxGroupsSetPrimary: durable('groups.setPrimary'),
    /** Session-only duty for the current primary group, guarded by revision. */
    fsxGroupsSetDuty(handle, enabled, expectedRev, cb) {
      return Adapter.call('groups.setDuty', handle, { enabled, expectedRev: decimal(expectedRev) }, null, cb);
    },
    /** Durable: to another character, of `kind` (default the default kind). */
    fsxMoneyTransfer: durable('money.transfer', ORDERED),
    /** Durable: between two kinds of the actor (deposit and withdraw). */
    fsxMoneyMove: durable('money.move', ORDERED),
    /** Durable: credit from issuance under this resource's budget. */
    fsxMoneyPay: durable('money.pay', ORDERED),
    /** Durable: debit to a group account or the sink. */
    fsxMoneyCharge: durable('money.charge', ORDERED),
    /** One page of the actor's ledger entries, newest first; `kind` optional. */
    fsxMoneyHistory(handle, kind, cursor, cb) {
      const input = cursorInput(cursor);
      if (kind !== undefined && kind !== null) input.kind = kind;
      return Adapter.call('money.history', handle, input, null, cb);
    },
    /** A group account's balance, for the actor at its account grade. */
    fsxMoneyGroupBalance(handle, groupId, cb) {
      return Adapter.call('money.groupBalance', handle, { groupId }, null, cb);
    },
    /** Durable: between the actor's default kind and a group account. */
    fsxMoneyGroupMove: durable('money.groupMove', ORDERED),
    /** Durable: an open invoice to another character, from the actor or a group. */
    fsxInvoiceCreate: durable('invoice.create', ORDERED),
    /** Durable, resource-level (invoice.send_any): an invoice this resource issues. */
    fsxInvoiceCreateAny: staff('invoice.createAny', ORDERED),
    /** Durable, resource-level: cancel an open invoice this resource issued. */
    fsxInvoiceCancelAny: staff('invoice.cancelAny', ORDERED),
    /** Durable: pay an open invoice from the actor's default kind. */
    fsxInvoicePay: durable('invoice.pay', ORDERED),
    /** Durable: cancel an open invoice the actor sent. */
    fsxInvoiceCancel: durable('invoice.cancel', ORDERED),
    /** One page of the actor's invoices, `role` 'received' or 'sent'. */
    fsxInvoiceList(handle, role, cursor, cb) {
      const input = cursorInput(cursor);
      if (role !== undefined && role !== null) input.role = role;
      return Adapter.call('invoice.list', handle, input, null, cb);
    },
    /**
     * One page of a container in slot order with its version: the actor's
     * bag, or `container` `{ kind = 'stash' | 'drop', id }` or
     * `{ kind = 'vehicle', id, part = 'trunk' | 'glovebox' }`.
     */
    fsxInventoryList(handle, cursor, cb, container) {
      const input = cursorInput(cursor);
      if (container !== undefined && container !== null) input.container = containerRef(container);
      return Adapter.call('inventory.list', handle, input, null, cb, null, ORDERED);
    },
    fsxInventoryMove: durable('inventory.move'),
    /** Durable: one stack between the bag and a stash, drop or vehicle part, or inside one. */
    fsxInventoryTransfer(handle, input, operationId, cb) {
      return Adapter.call('inventory.transfer', handle, transferInput(input), operationId, cb, null, ORDERED);
    },
    /**
     * Durable: a new drop at `position` (metres) in `bucket`. A position the
     * wire cannot carry is INVALID_ARGUMENT here, and nothing is sent.
     */
    fsxInventoryDrop(handle, input, operationId, cb) {
      const who = Adapter.consumer();
      if (who.error) return who.error;
      const clean = pick(input, INPUTS['inventory.drop']);
      if (clean.expectedVersion !== undefined) clean.expectedVersion = decimal(clean.expectedVersion);
      if (clean.position !== undefined) {
        const position = wirePosition(clean.position);
        if (!position) {
          return Adapter.err('INVALID_ARGUMENT', 'position must be { x, y, z }: finite numbers of metres within 20000', 'fix');
        }
        clean.position = position;
      }
      return Adapter.call('inventory.drop', handle, clean, operationId, cb, null, ORDERED);
    },
    /** Durable: items from the actor's bag to another live character's bag. */
    fsxInventoryGive(handle, input, operationId, cb) {
      const clean = pick(input, INPUTS['inventory.give']);
      if (clean.expectedVersion !== undefined) clean.expectedVersion = decimal(clean.expectedVersion);
      return Adapter.call('inventory.give', handle, clean, operationId, cb, null, ORDERED);
    },
    /** Resource-level: one page of open drops by ID, positions in metres. */
    fsxInventoryDrops(cursor, cb) {
      return Adapter.callResource(Adapter.consumer(), 'inventory.drops', cursorInput(cursor), cb, dropsPage, ORDERED);
    },
    /**
     * Resource-level: every page of the item and stash definitions, merged
     * into one `{ configDigest, drops, items, stashes }`. Any error ends it.
     */
    fsxInventoryCatalog(cb) {
      // Later pages are sent from a callback, where the invoking resource
      // is gone: keep the one resolved now.
      return readCatalog(Adapter.consumer(), cb);
    },
    /** Use the item in a slot: its `[items.<id>.use]` removes and changes statuses. */
    fsxInventoryUse: durable('inventory.use'),
    /** Resource-level active character lookup by public number or ID. */
    fsxCharacterLookup(input, cb) {
      return Adapter.callResource(Adapter.consumer(), 'character.lookup', pick(input, ['kind', 'value', 'characterId']), cb);
    },
    /** Resource-level admission check for trusted adapter use. */
    fsxModerationCheck(input, cb) {
      return Adapter.callResource(Adapter.consumer(), 'moderation.check', pick(input, ['identifiers', 'tokens']), cb);
    },
    /** Durable licence changes: a handle, or nil for the resource's own. */
    fsxLicensesIssue: licenseChange('licenses.issue'),
    fsxLicensesSuspend: licenseChange('licenses.suspend'),
    fsxLicensesRevoke: licenseChange('licenses.revoke'),
    /** Resource-level: a character's configured licences (licenses.read). */
    fsxLicensesList(input, cb) {
      return Adapter.callResource(Adapter.consumer(), 'licenses.list', pick(input, INPUTS['licenses.list']), cb);
    },
    /** Resource-level: an active character's licences by ID or public number. */
    fsxLicensesCheck(input, cb) {
      return Adapter.callResource(Adapter.consumer(), 'licenses.check', pick(input, INPUTS['licenses.check']), cb);
    },
    /**
     * Durable, resource-level ban without a staff actor (moderation.ban_any).
     * Once it commits, the banned account's joined players are dropped with
     * the ban's text before the callback runs.
     */
    fsxModerationBanAny(target, input, operationId, cb) {
      if (typeof cb !== 'function') return Adapter.err('INVALID_ARGUMENT', 'a callback is required', 'fix');
      const [wire, refused] = banTarget(target);
      if (refused) return refused;
      const clean = { target: wire, ...pick(input, INPUTS['moderation.banAny']) };
      return Adapter.callResource(Adapter.consumer(), 'moderation.banAny', clean, (receipt, error) => {
        if (receipt && receipt.status === 'committed' && receipt.result) {
          const r = receipt.result;
          Adapter.dropAccount(r.accountRef, FSXGate.banText({ banId: r.banId, until: r.until, reason: clean.reason }));
        }
        cb(receipt, error);
      }, null, { operationId });
    },
    /** Durable, resource-level character admin (character.admin). */
    fsxCharacterRename: staff('character.rename'),
    fsxCharacterForceDelete: staff('character.forceDelete', ORDERED),
    fsxCharacterSetSlots: staff('character.setSlots'),
    /** One page of this resource's namespace of the player's account. */
    fsxDataGetAccount(handle, input, cb) {
      const clean = pick(input, INPUTS['data.getAccount']);
      if (clean.keys !== undefined) clean.keys = list(clean.keys);
      return Adapter.call('data.getAccount', handle, clean, null, cb, dataPage);
    },
    /** Durable compare-and-set in this resource's account namespace; value nil deletes. */
    fsxDataSetAccount(handle, input, operationId, cb) {
      const clean = pick(input, INPUTS['data.setAccount']);
      clean.value = storedValue(input);
      if (clean.expectedVersion !== undefined) clean.expectedVersion = decimal(clean.expectedVersion);
      return Adapter.call('data.setAccount', handle, clean, operationId, cb);
    },
    fsxDataGet(handle, input, cb) {
      return Adapter.call('data.get', handle, pick(input, ['characterId', 'namespace', 'keys', 'cursor']), null, cb, dataPage);
    },
    fsxDataSet(handle, input, operationId, cb) {
      const clean = pick(input, INPUTS['data.set']);
      clean.value = storedValue(input);
      if (clean.expectedVersion !== undefined) clean.expectedVersion = decimal(clean.expectedVersion);
      return Adapter.call('data.set', handle, clean, operationId, cb, null, ORDERED);
    },
    fsxSessionSave(handle, input, cb) {
      const clean = pick(input, ['position', 'bucket', 'health', 'armour']);
      if (clean.position !== undefined) {
        clean.position = wirePlacement(clean.position);
        if (!clean.position) return Adapter.err('INVALID_ARGUMENT', 'position must include finite x, y, z and heading values', 'fix');
      }
      return Adapter.call('session.save', handle, clean, null, cb);
    },
    fsxSessionSetState: durable('session.setState'),
    fsxModerationBan: durable('moderation.ban'),
    fsxModerationUnban: durable('moderation.unban'),
    fsxModerationBans(handle, input, cb) {
      return Adapter.call('moderation.bans', handle, pick(input, ['active', 'cursor']), null, cb);
    },
    /** Durable: issue items into a bag under the resource's hourly budget. */
    fsxInventoryGrant: durable('inventory.grant'),
    /** Durable: remove items from a bag slot, with no destination. */
    fsxInventoryTake: durable('inventory.take'),
    /** Durable: replace a unique instance's metadata. */
    fsxInventorySetMetadata: durable('inventory.setMetadata'),
    /** Durable: remove units of one item across bag slots, in slot order. */
    fsxInventoryTakeItem: durable('inventory.takeItem'),
    /** Durable: a bag's slot and mass limits. */
    fsxInventorySetBagLimit: durable('inventory.setBagLimit'),
    /** Durable joint-account changes; the money moves are ordered. */
    fsxAccountsCreate: durable('accounts.create'),
    fsxAccountsAddMember: durable('accounts.addMember'),
    fsxAccountsSetRole: durable('accounts.setRole'),
    fsxAccountsRemoveMember: durable('accounts.removeMember'),
    fsxAccountsDeposit: durable('accounts.deposit', ORDERED),
    fsxAccountsWithdraw: durable('accounts.withdraw', ORDERED),
    fsxAccountsTransfer: durable('accounts.transfer', ORDERED),
    /** The joint accounts the actor is a member of. */
    fsxAccountsList(handle, cb) {
      return Adapter.call('accounts.list', handle, {}, null, cb);
    },
    /** One joint account of the actor, with its members. */
    fsxAccountsGet(handle, accountId, cb) {
      return Adapter.call('accounts.get', handle, { accountId }, null, cb);
    },
    /** One page of a joint account's ledger entries, newest first. */
    fsxAccountsHistory(handle, accountId, cursor, cb) {
      return Adapter.call('accounts.history', handle, { accountId, ...cursorInput(cursor) }, null, cb);
    },
    /** Durable, resource-level: define or replace a runtime stash. */
    fsxStashDefine(input, operationId, cb) {
      const clean = pick(input, INPUTS['stash.define']);
      const owner = stashOwner(clean.owner);
      if (owner === undefined) delete clean.owner;
      else clean.owner = owner;
      return Adapter.callResource(Adapter.consumer(), 'stash.define', clean, cb, null, { ...ORDERED, operationId });
    },
    /** Durable, resource-level: remove a runtime stash this resource defined. */
    fsxStashRemove: staff('stash.remove', ORDERED),
    /** Durable, resource-level: pause or resume a character's payroll. */
    fsxMoneySetPayroll: staff('money.setPayroll'),
    /** One page of the actor's owned and keyed vehicles. */
    fsxVehiclesList(handle, cursor, cb) {
      return Adapter.call('vehicle.list', handle, cursorInput(cursor), null, cb, vehiclePage);
    },
    /** Resource-level: one vehicle by exactly one of `vehicleId` or `plate`. */
    fsxVehiclesGet(input, cb) {
      return Adapter.callResource(Adapter.consumer(), 'vehicle.get', pick(input, ['vehicleId', 'plate']), cb, oneVehicle);
    },
    /** Durable: a new vehicle with a minted plate and VIN. */
    fsxVehiclesRegister: durable('vehicle.register', ORDERED),
    /**
     * Durable: where the vehicle is: `garage:<id>`, `impound` or `out`.
     * Without a handle, resource-level under vehicle.store_any.
     */
    fsxVehiclesSetStored: either('vehicle.setStored'),
    /** Durable: replace the vehicle's props object; without a handle under vehicle.update_any. */
    fsxVehiclesSetProps: either('vehicle.setProps'),
    /** Durable: give the vehicle to another character; clears its keys. */
    fsxVehiclesTransfer: durable('vehicle.transfer', ORDERED),
    /** Durable: replace the vehicle's key holders. */
    fsxVehiclesSetKeys: durable('vehicle.setKeys', ORDERED),
    /** Durable, resource-level: a new plate for a vehicle. */
    fsxVehiclesSetPlate: staff('vehicle.setPlate', ORDERED),
    /** Durable, resource-level: deregister a vehicle. */
    fsxVehiclesDeregister: staff('vehicle.deregister', ORDERED),
    /** Resource-level: one page of a character's or group's vehicles. */
    fsxVehiclesListByOwner(input, cb) {
      return Adapter.callResource(Adapter.consumer(), 'vehicles.listByOwner', pick(input, INPUTS['vehicles.listByOwner']), cb, vehiclePage);
    },
    /** Resource-level: one page of the vehicles that are out. */
    fsxVehiclesListOut(cursor, cb) {
      return Adapter.callResource(Adapter.consumer(), 'vehicles.listOut', cursorInput(cursor), cb, vehiclePage);
    },
    /** A signed status delta in thousandths, clamped. */
    fsxStatusAdjust: durable('status.adjust'),
    /** The active terms of an allowed offer. Reserves nothing. */
    fsxShopOffer(handle, offerId, cb) {
      return Adapter.call('shop.offer', handle, { offerId }, null, cb);
    },
    fsxShopPurchase: durable('shop.purchase', ORDERED),
    /**
     * Local: whether a ready actor holds `groupId` at `minGrade` (default
     * 0) or above, from its installed view. False is a successful answer.
     */
    fsxGroupsHas(handle, groupId, minGrade) {
      const refused = groupReader();
      if (refused) return refused;
      const grade = minGrade === undefined || minGrade === null ? 0 : minGrade;
      if (!FSXRoster.validGroup(groupId) || !FSXRoster.validGrade(grade)) {
        return [null, Adapter.err('INVALID_ARGUMENT', 'groupId must be a group key and minGrade 0 to 255', 'fix')];
      }
      const at = Adapter.current(handle);
      if (!at) return [null, Adapter.err('STALE_SESSION', 'the handle is no longer current', 'refresh')];
      const r = at.record;
      if (r.state !== 'ready' || !r.view || r.repair) {
        return [null, Adapter.err('NOT_READY', 'character is not ready', 'refresh')];
      }
      if (!Object.hasOwn(r.view, 'groups')) {
        return [null, Adapter.err('UNSUPPORTED', 'the groups module is not enabled', 'fix')];
      }
      return [FSXRoster.holds(r.view, groupId, grade), null];
    },
    /**
     * Local: ready members of a group, or with `dutyOnly` those on duty
     * with it as their primary job. Zero is a successful answer.
     */
    fsxGroupsCount(groupId, dutyOnly) {
      const refused = groupReader();
      if (refused) return refused;
      if (!FSXRoster.validGroup(groupId)) {
        return [null, Adapter.err('INVALID_ARGUMENT', 'groupId must be a group key', 'fix')];
      }
      if (dutyOnly !== undefined && dutyOnly !== null && typeof dutyOnly !== 'boolean') {
        return [null, Adapter.err('INVALID_ARGUMENT', 'dutyOnly must be a boolean', 'fix')];
      }
      return [Adapter.roster.count(groupId, dutyOnly === true), null];
    },
    /**
     * Local: whether the calling resource holds `name`. The core grants only
     * capabilities of enabled modules, so this covers both. The core still
     * checks every operation.
     */
    fsxHasCapability(name) {
      const who = Adapter.consumer();
      if (who.error) return [null, who.error];
      if (who.entry.denied) return [false, null];
      if (!who.entry.registered) {
        return [null, Adapter.err('NOT_READY', 'resource is not registered yet', 'refresh')];
      }
      return [typeof name === 'string' && who.entry.grants.includes(name), null];
    },
  };

  for (const [name, fn] of Object.entries(api)) exports(name, fn);
  /** Used by server/items.js and server/resource_calls.js. */
  globalThis.FSXGameplay = Object.freeze({ INPUTS, storedValue, readCatalog, pick, decimal, object, propsIn, oneVehicle, containerRef });
})();
