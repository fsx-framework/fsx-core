// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * Resource-level calls on any character or group, online or not, and on
 * the calling resource's own containers. They take no handle; each write's
 * receipt is the calling resource's own, read with
 * FSX.operation.get(nil, id). Loads after server/gameplay.js and copies
 * inputs field by field as it does. The core checks every grant, budget
 * and input.
 *
 * Every write here is ordered: the notices it caused reach the handlers
 * before its callback.
 */
(() => {
  const Adapter = globalThis.FSXAdapter;
  const { pick, decimal, object, propsIn, containerRef } = globalThis.FSXGameplay;

  /** Documented wire inputs per method, in wire field names. */
  const INPUTS = Object.freeze({
    'money.payAny': ['characterId', 'groupId', 'kind', 'amount', 'reason'],
    'money.chargeAny': ['characterId', 'groupId', 'kind', 'amount', 'reason', 'toGroup'],
    'money.balanceAny': ['characterId', 'groupId'],
    'vehicle.registerAny': ['characterId', 'groupId', 'minGrade', 'model', 'plate', 'props', 'class', 'stored'],
    'vehicle.transferAny': ['vehicleId', 'toCharacterId', 'toGroupId', 'minGrade', 'expectedVersion', 'reason'],
    'inventory.grantTo': ['container', 'itemId', 'quantity', 'metadata', 'reason'],
    'inventory.takeFrom': ['container', 'itemId', 'quantity', 'slot', 'metadata', 'reason'],
  });

  function clean(method, input) {
    const out = pick(input, INPUTS[method]);
    if (out.expectedVersion !== undefined) out.expectedVersion = decimal(out.expectedVersion);
    if (out.metadata !== undefined) out.metadata = object(out.metadata);
    if (out.props !== undefined) out.props = propsIn(out.props);
    if (out.container !== undefined) out.container = containerRef(out.container);
    return out;
  }

  /** A durable call: `(input, operationId, cb)`. */
  function write(method) {
    return (input, operationId, cb) => Adapter.callResource(
      Adapter.consumer(), method, clean(method, input), cb, null, { ordered: true, operationId },
    );
  }

  /** A read: `(input, cb)`. */
  function read(method) {
    return (input, cb) => Adapter.callResource(Adapter.consumer(), method, clean(method, input), cb);
  }

  const api = {
    /** Credit a character or a group account from issuance, under the resource's budget. */
    fsxMoneyPayAny: write('money.payAny'),
    /** Debit a character or a group account, to a group account or the sink. */
    fsxMoneyChargeAny: write('money.chargeAny'),
    /** Every account kind of a character, or a group account. */
    fsxMoneyBalanceAny: read('money.balanceAny'),
    /** Register a vehicle for a character or a group, with the plate wanted, under the resource's budget. */
    fsxVehiclesRegisterAny: write('vehicle.registerAny'),
    /** Give any vehicle to a character or a group; clears its keys. */
    fsxVehiclesTransferAny: write('vehicle.transferAny'),
    /** Put items into the resource's own stash or a vehicle part, under its budget. */
    fsxInventoryGrantTo: write('inventory.grantTo'),
    /** Take items out of the resource's own stash or a vehicle part. */
    fsxInventoryTakeFrom: write('inventory.takeFrom'),
    /** One page of the resource's own stash or a vehicle part. */
    fsxInventoryListContainer(container, cursor, cb) {
      const input = { container: containerRef(container) };
      if (cursor !== undefined && cursor !== null) input.cursor = cursor;
      return Adapter.callResource(Adapter.consumer(), 'inventory.listContainer', input, cb, null, { ordered: true });
    },
  };

  for (const [name, fn] of Object.entries(api)) exports(name, fn);
})();
