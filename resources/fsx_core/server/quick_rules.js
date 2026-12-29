// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * What a simple change does to a player, decided as the core decides it.
 * Pure functions; loads before server/quick.js.
 *
 * Each rule answers only when the change is certain to be committed: the
 * result the core's receipt will hold, and what it changes. For anything
 * else, a decline included, it answers null and the core decides.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(function (root) {
  const { createHash } = require('node:crypto');

  /** fsx-types `MAX_AMOUNT` and the most a wallet holds. */
  const MAX_AMOUNT = 9000000000000;
  const MAX_UNITS = 100;
  /** Units of a unique item one call gives or takes (fsx-domain `MAX_UNIQUE_GRANT`). */
  const MAX_UNIQUE = 16;
  const MAX_DETAILS_BYTES = 1024;
  const MAX_WIRE_INT = 2147483647;
  const DETAIL_KEY = /^[a-z0-9_]{1,32}$/;
  const MAX_VALUE_BYTES = 8000;
  const MAX_VALUE_DEPTH = 6;
  const MAX_REASON = 48;
  const MAX_KEY = 64;
  const VERSION = /^[1-9][0-9]{0,14}$/;

  /** A canonical positive amount as a number, or null. */
  function amountOf(v) {
    if (typeof v !== 'string' || v.length === 0 || v.length > 13) return null;
    let n = 0;
    for (let i = 0; i < v.length; i++) {
      const c = v.charCodeAt(i) - 48;
      if (c < 0 || c > 9) return null;
      n = n * 10 + c;
    }
    return v.charCodeAt(0) !== 48 && n <= MAX_AMOUNT ? n : null;
  }

  /** Whether `v` is 1 to `max` of `a-z 0-9 . _ -`. */
  function nameOk(v, max) {
    if (typeof v !== 'string' || v.length === 0 || v.length > max) return false;
    for (let i = 0; i < v.length; i++) {
      const c = v.charCodeAt(i);
      if (!((c >= 97 && c <= 122) || (c >= 48 && c <= 57) || c === 45 || c === 46 || c === 95)) return false;
    }
    return true;
  }
  const reasonOk = (v) => nameOk(v, MAX_REASON);
  const unitsOk = (v) => Number.isInteger(v) && v >= 1 && v <= MAX_UNITS;
  /** Whether `input` has no other field than `allowed`. */
  function only(input, allowed) {
    for (const k in input) if (Object.hasOwn(input, k) && !allowed.includes(k)) return false;
    return true;
  }

  /** The balance of account kind `kind` in a view, or null. */
  function balanceOf(view, kind, cfg) {
    if (!cfg.floors || !Object.hasOwn(cfg.floors, kind)) return null;
    const text = view.accounts ? view.accounts[kind] : kind === cfg.defaultKind ? view.balance : undefined;
    const n = typeof text === 'string' ? Number(text) : NaN;
    return Number.isSafeInteger(n) ? n : null;
  }

  /** Whether the balance of `kind` stays within its limits after `change`. */
  function fits(view, kind, change, cfg) {
    const balance = typeof kind === 'string' ? balanceOf(view, kind, cfg) : null;
    if (balance === null) return false;
    return change > 0 ? balance + change <= MAX_AMOUNT : balance + change >= Number(cfg.floors[kind]);
  }

  /**
   * `money.pay`, `money.charge` or `money.move` by the character `me`:
   * `{ result, money: { kind: signed change } }`, or null.
   */
  function money(method, input, me, view, cfg) {
    const amount = amountOf(input.amount);
    if (amount === null) return null;
    if (method === 'money.move') {
      if (!only(input, ['from', 'to', 'amount']) || input.from === input.to) return null;
      if (!fits(view, input.from, -amount, cfg) || !fits(view, input.to, amount, cfg)) return null;
      return {
        result: { from: input.from, to: input.to, amount: input.amount, currency: cfg.currency },
        money: { [input.from]: -amount, [input.to]: amount },
      };
    }
    const change = method === 'money.pay' ? amount : -amount;
    if (!only(input, ['characterId', 'kind', 'amount', 'reason']) || !reasonOk(input.reason)) return null;
    if (!fits(view, input.kind, change, cfg)) return null;
    return {
      result: { characterId: me, kind: input.kind, amount: input.amount, currency: cfg.currency },
      money: { [input.kind]: change },
    };
  }

  const nextVersion = (v) => (typeof v === 'string' && VERSION.test(v) ? String(Number(v) + 1) : null);
  const ITEM_FIELDS = ['characterId', 'itemId', 'quantity', 'reason'];
  const UNIQUE_FIELDS = [...ITEM_FIELDS, 'metadata'];
  const SLOT_FIELDS = [...ITEM_FIELDS, 'slot', 'expectedVersion', 'instanceId'];
  const itemInput = (input, fields = ITEM_FIELDS) => only(input, fields) && unitsOk(input.quantity) && reasonOk(input.reason);

  const isObject = (v) => v !== null && typeof v === 'object' && !Array.isArray(v);
  const detailText = (v) => typeof v === 'string' && v.isWellFormed();
  const detailCount = (v) => Number.isInteger(v) && v >= 0 && v <= MAX_WIRE_INT && !Object.is(v, -0);
  const detail = (v) => typeof v === 'boolean' || detailText(v) || detailCount(v);
  const detailFields = (v, ok) => Object.keys(v).every((k) => DETAIL_KEY.test(k) && ok(v[k]));

  /** Whether the keys the core knows of a weapon have their types. */
  function weaponOk(v) {
    if (v.serial !== undefined && !(detailText(v.serial) && v.serial !== '' && Buffer.byteLength(v.serial) <= 32)) return false;
    if (v.ammo !== undefined && !detailCount(v.ammo)) return false;
    if (v.components !== undefined && !(Array.isArray(v.components) && v.components.every(detailText))) return false;
    return v.durability === undefined || (detailCount(v.durability) && v.durability <= 100);
  }

  /** A copy of `v` as details of a unique item, which the core stores as they are, or null. */
  function details(v) {
    if (!isObject(v)) return null;
    const inner = (x) => (Array.isArray(x) ? x.every(detail) : isObject(x) ? detailFields(x, detail) : detail(x));
    if (!detailFields(v, inner) || !weaponOk(v)) return null;
    const text = JSON.stringify(v);
    return Buffer.byteLength(text) <= MAX_DETAILS_BYTES ? JSON.parse(text) : null;
  }

  /**
   * `inventory.grant` of a stackable item into the listed `bag` of `mass`
   * grams, with `left` units of the hourly budget: partial stacks in slot
   * order, then the lowest empty slots. `{ result, bag }` or null.
   */
  function grant(input, me, bag, def, mass, left) {
    if (!itemInput(input) || !def || def.unique || mass === null || input.quantity > left) return null;
    const version = nextVersion(bag.version);
    if (version === null || mass + def.massG * input.quantity > bag.massLimitG) return null;
    let rest = input.quantity;
    const items = bag.items.map((s) => {
      if (rest === 0 || s.itemId !== def.id || s.quantity >= def.stackLimit) return s;
      const add = Math.min(def.stackLimit - s.quantity, rest);
      rest -= add;
      return { ...s, quantity: s.quantity + add };
    });
    if (rest > 0) {
      const used = new Set(items.map((s) => s.slot));
      for (let slot = 1; slot <= bag.slotLimit && rest > 0; slot++) {
        if (used.has(slot)) continue;
        const add = Math.min(def.stackLimit, rest);
        rest -= add;
        items.push({ slot, itemId: def.id, label: def.label, quantity: add });
      }
      if (rest > 0) return null;
      items.sort((a, b) => a.slot - b.slot);
    }
    return {
      result: { characterId: me, itemId: def.id, quantity: input.quantity, version },
      bag: { ...bag, version, items },
    };
  }

  /**
   * The instance IDs the core makes for `count` units of a unique item granted
   * under `operationId` (fsx-storage `inventory::instances`).
   */
  function numbers(me, resource, operationId, count) {
    const seed = `character\0${me}\0${resource}\0${operationId}`;
    return Array.from({ length: count }, (_, n) => {
      const hash = createHash('sha256');
      for (const part of ['fsx-instance', seed, String(n)]) {
        const length = Buffer.alloc(8);
        length.writeUInt32BE(Buffer.byteLength(part), 4);
        hash.update(length).update(part);
      }
      return `inst_${hash.digest('hex').slice(0, 32)}`;
    });
  }

  /**
   * `inventory.grant` of a unique item: one empty slot per unit, the lowest
   * first. `numbers(n)` are the instance IDs the core will make for them.
   */
  function grantUnique(input, me, bag, def, mass, left, numbers) {
    if (!itemInput(input, UNIQUE_FIELDS) || !def || !def.unique || mass === null) return null;
    const { quantity } = input;
    const version = nextVersion(bag.version);
    const metadata = details(input.metadata === undefined ? {} : input.metadata);
    if (metadata === null || version === null || quantity > left || quantity > MAX_UNIQUE) return null;
    if (mass + def.massG * quantity > bag.massLimitG) return null;
    const used = new Set(bag.items.map((s) => s.slot));
    const free = [];
    for (let slot = 1; slot <= bag.slotLimit && free.length < quantity; slot++) if (!used.has(slot)) free.push(slot);
    if (free.length < quantity) return null;
    const instanceIds = numbers(quantity);
    const items = [...bag.items, ...free.map((slot, i) => ({ slot, itemId: def.id, label: def.label, quantity: 1, instanceId: instanceIds[i], metadata }))];
    items.sort((a, b) => a.slot - b.slot);
    return {
      result: { characterId: me, itemId: def.id, quantity, version, instanceIds, metadata },
      bag: { ...bag, version, items },
    };
  }

  /**
   * `inventory.take` out of one slot of the bag as the script saw it:
   * `{ result, bag }` or null.
   */
  function take(input, me, bag) {
    const { slot, itemId, quantity, reason, instanceId } = input;
    if (!itemInput(input, SLOT_FIELDS) || input.expectedVersion !== bag.version) return null;
    const version = nextVersion(bag.version);
    const place = bag.items.findIndex((s) => s.slot === slot);
    const stack = bag.items[place];
    if (version === null || !stack || stack.itemId !== itemId || stack.quantity < quantity) return null;
    if (instanceId !== undefined && instanceId !== stack.instanceId) return null;
    const rest = stack.quantity - quantity;
    const items = rest > 0 ? bag.items.with(place, { ...stack, quantity: rest }) : bag.items.toSpliced(place, 1);
    const result = { characterId: me, itemId, quantity, reason, version, slots: [{ slot, itemId, quantity: rest }] };
    if (stack.instanceId !== undefined) Object.assign(result, { instanceId: stack.instanceId, metadata: stack.metadata });
    return { result, bag: { ...bag, version, items } };
  }

  /** `inventory.setMetadata` of the unique item the script saw in a slot: `{ result, bag }` or null. */
  function setMetadata(input, me, bag) {
    const { slot, instanceId } = input;
    if (!only(input, ['characterId', 'slot', 'instanceId', 'metadata', 'expectedVersion'])) return null;
    if (typeof instanceId !== 'string' || input.expectedVersion !== bag.version) return null;
    const version = nextVersion(bag.version);
    const metadata = details(input.metadata);
    const place = bag.items.findIndex((s) => s.slot === slot);
    const stack = bag.items[place];
    if (version === null || metadata === null || !stack || stack.instanceId !== instanceId) return null;
    return {
      result: { characterId: me, slot, itemId: stack.itemId, instanceId, metadata, version },
      bag: { ...bag, version, items: bag.items.with(place, { ...stack, metadata }) },
    };
  }

  /** `inventory.takeItem`, lowest slots first: `{ result, bag }` or null. */
  function takeItem(input, me, bag, def) {
    if (!itemInput(input) || !def || (def.unique && input.quantity > MAX_UNIQUE)) return null;
    const version = nextVersion(bag.version);
    if (version === null) return null;
    let rest = input.quantity;
    const slots = [];
    const instanceIds = [];
    const items = [];
    for (const s of bag.items) {
      if (rest === 0 || s.itemId !== def.id) {
        items.push(s);
        continue;
      }
      const quantity = s.quantity - Math.min(s.quantity, rest);
      rest -= s.quantity - quantity;
      slots.push({ slot: s.slot, itemId: def.id, quantity });
      if (s.instanceId !== undefined) instanceIds.push(s.instanceId);
      if (quantity > 0) items.push({ ...s, quantity });
    }
    if (rest > 0) return null;
    const result = { characterId: me, itemId: def.id, quantity: input.quantity, reason: input.reason, version, slots };
    if (instanceIds.length > 0) result.instanceIds = instanceIds;
    return { result, bag: { ...bag, version, items } };
  }

  function depthOf(v) {
    if (v === null || typeof v !== 'object') return 0;
    let most = 0;
    for (const item of Array.isArray(v) ? v : Object.values(v)) most = Math.max(most, depthOf(item));
    return most + 1;
  }

  /**
   * `data.set` of a key whose version is known: `known` is `{ last, keys }`
   * of the namespace. `{ result, version }` or null.
   */
  function data(input, known, encodable) {
    if (!known || !only(input, ['characterId', 'key', 'value', 'expectedVersion'])) return null;
    const { value } = input;
    if (value === null || typeof value !== 'object') return null;
    if (depthOf(value) > MAX_VALUE_DEPTH || !encodable(input)) return null;
    if (Buffer.byteLength(JSON.stringify(value)) > MAX_VALUE_BYTES) return null;
    return next(input.key, input.expectedVersion, known);
  }

  /** `data` for a value that may be stored: the version the write takes. */
  function next(key, expected, known) {
    if (!known || !nameOk(key, MAX_KEY)) return null;
    const current = known.keys.get(key);
    if (current === undefined || (expected !== current && expected !== String(current))) return null;
    const version = known.last + 1;
    return Number.isSafeInteger(version) ? { result: { version: String(version) }, version } : null;
  }

  /**
   * The change of a payment (`sign` 1) or a charge (-1) of `text` on `kind`,
   * or 0 when it is not certain.
   */
  function change(sign, kind, text, reason, view, cfg) {
    const amount = amountOf(text);
    return amount !== null && reasonOk(reason) && fits(view, kind, sign * amount, cfg) ? sign * amount : 0;
  }

  /**
   * Whether `value` is a small object of plain fields, stored as it is: no
   * other check of a stored value can refuse it.
   */
  function small(value) {
    if (value === null || typeof value !== 'object' || Array.isArray(value)) return false;
    let bytes = 2;
    let fields = 0;
    for (const k in value) {
      const v = value[k];
      bytes += k.length * 6 + 24;
      if (typeof v === 'string') {
        if (v.charCodeAt(0) === 126 || !v.isWellFormed()) return false; // "~"
        bytes += v.length * 6;
      } else if (typeof v === 'number') {
        if (!Number.isInteger(v) || v < 0 || v > 2147483647 || Object.is(v, -0)) return false;
      } else if (typeof v !== 'boolean') {
        return false;
      }
      if (++fields > 32 || bytes > MAX_VALUE_BYTES || !k.isWellFormed()) return false;
    }
    return fields > 0;
  }

  const api = Object.freeze({ change, small, next, money, grant, grantUnique, take, takeItem, setMetadata, details, numbers, data, balanceOf });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXQuickRules = api;
})(globalThis);
