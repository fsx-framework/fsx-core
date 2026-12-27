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
  /** fsx-types `MAX_AMOUNT` and the most a wallet holds. */
  const MAX_AMOUNT = 9000000000000;
  const MAX_UNITS = 100;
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
  const itemInput = (input) => only(input, ITEM_FIELDS) && unitsOk(input.quantity) && reasonOk(input.reason);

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

  /** `inventory.takeItem` of a stackable item, lowest slots first: `{ result, bag }` or null. */
  function takeItem(input, me, bag, def) {
    if (!itemInput(input) || !def || def.unique) return null;
    const version = nextVersion(bag.version);
    if (version === null) return null;
    let rest = input.quantity;
    const slots = [];
    const items = [];
    for (const s of bag.items) {
      if (rest === 0 || s.itemId !== def.id) {
        items.push(s);
        continue;
      }
      const quantity = s.quantity - Math.min(s.quantity, rest);
      rest -= s.quantity - quantity;
      slots.push({ slot: s.slot, itemId: def.id, quantity });
      if (quantity > 0) items.push({ ...s, quantity });
    }
    if (rest > 0) return null;
    return {
      result: { characterId: me, itemId: def.id, quantity: input.quantity, reason: input.reason, version, slots },
      bag: { ...bag, version, items },
    };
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

  const api = Object.freeze({ change, small, next, money, grant, takeItem, data, balanceOf });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXQuickRules = api;
})(globalThis);
