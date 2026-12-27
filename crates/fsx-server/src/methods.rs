// SPDX-License-Identifier: GPL-3.0-only
//! The `call` method catalog: every wire method, the capability it needs and
//! whether its frame carries an operation ID, and the read grant of every
//! projected field. Plain data with no dependencies, so the access-control
//! tests include this file and check every entry: a method added here is
//! covered by them without a hand-kept list.

/// One wire method.
#[derive(Clone, Copy, Debug)]
pub struct Method {
    pub name: &'static str,
    /// The grant a resource needs to call it.
    pub capability: &'static str,
    /// The frame carries an `operationId` (durable calls and receipt
    /// lookups); every other method refuses one.
    pub operation: bool,
}

const fn method(name: &'static str, capability: &'static str, operation: bool) -> Method {
    Method {
        name,
        capability,
        operation,
    }
}

/// Every method but `readFresh`, whose grant depends on its field.
pub const METHODS: &[Method] = &[
    method("character.list", "character.select", false),
    method("character.select", "character.select", false),
    method("character.logout", "character.select", false),
    method("character.create", "character.create", true),
    method("character.setProfile", "character.create", true),
    method("character.delete", "character.delete", true),
    method("character.lookup", "profile.lookup", false),
    method("data.get", "data.read", false),
    method("data.set", "data.write", true),
    // The world data store.
    method("data.getShared", "data.read_shared", false),
    method("data.listShared", "data.read_shared", false),
    method("data.setShared", "data.write_shared", true),
    method("session.save", "session.write", false),
    method("session.setState", "session.write", true),
    method("moderation.ban", "moderation.ban", true),
    method("moderation.unban", "moderation.ban", true),
    method("moderation.bans", "moderation.read", false),
    method("moderation.check", "moderation.read", false),
    method("operation.get", "operation.read", true),
    method("operation.resolve", "operation.resolve", true),
    method("operation.recent", "operation.read", false),
    method("groups.assign", "groups.manage", true),
    method("groups.remove", "groups.manage", true),
    method("groups.setPrimary", "groups.primary", true),
    method("groups.setDuty", "groups.duty", false),
    method("groups.list", "groups.read", false),
    // Members, staff management and the catalog.
    method("groups.members", "groups.read", false),
    method("groups.membersAny", "groups.read_any", false),
    method("groups.assignAny", "groups.manage_any", true),
    method("groups.removeAny", "groups.manage_any", true),
    method("groups.setPrimaryAny", "groups.manage_any", true),
    method("groups.catalog", "groups.read", false),
    method("money.transfer", "money.transfer", true),
    method("money.balance", "money.read", false),
    // Account kinds, pay and charges, group accounts, invoices.
    method("money.move", "money.move", true),
    method("money.pay", "money.pay", true),
    method("money.charge", "money.charge", true),
    method("money.history", "money.read", false),
    method("money.groupBalance", "money.read", false),
    method("money.groupMove", "money.move", true),
    method("invoice.create", "invoice.send", true),
    method("invoice.pay", "invoice.pay", true),
    method("invoice.cancel", "invoice.send", true),
    method("invoice.list", "money.read", false),
    method("inventory.list", "inventory.read", false),
    method("inventory.move", "inventory.move", true),
    method("inventory.transfer", "inventory.transfer", true),
    method("inventory.drop", "inventory.drop", true),
    method("inventory.give", "inventory.give", true),
    method("inventory.use", "inventory.use", true),
    method("inventory.drops", "inventory.read", false),
    method("inventory.catalog", "inventory.read", false),
    method("inventory.grant", "inventory.grant", true),
    method("inventory.take", "inventory.take", true),
    method("inventory.setMetadata", "inventory.metadata", true),
    method("shop.offer", "shop.read", false),
    method("shop.purchase", "shop.buy", true),
    method("status.adjust", "status.adjust", true),
    method("vehicle.list", "vehicle.read", false),
    method("vehicle.get", "vehicle.read", false),
    method("vehicle.register", "vehicle.register", true),
    method("vehicle.setStored", "vehicle.store", true),
    method("vehicle.setProps", "vehicle.update", true),
    method("vehicle.setKeys", "vehicle.keys", true),
    method("vehicle.transfer", "vehicle.transfer", true),
    // Licences, anti-cheat bans, character admin, account data.
    method("licenses.issue", "licenses.issue", true),
    method("licenses.suspend", "licenses.issue", true),
    method("licenses.revoke", "licenses.issue", true),
    method("licenses.list", "licenses.read", false),
    method("licenses.check", "licenses.read", false),
    method("moderation.banAny", "moderation.ban_any", true),
    method("character.rename", "character.admin", true),
    method("character.forceDelete", "character.admin", true),
    method("character.setSlots", "character.admin", true),
    method("data.getAccount", "data.read_account", false),
    method("data.setAccount", "data.write_account", true),
    // Economy, inventory and vehicle extensions.
    method("inventory.takeItem", "inventory.take", true),
    method("inventory.setBagLimit", "inventory.capacity", true),
    method("stash.define", "stash.manage", true),
    method("stash.remove", "stash.manage", true),
    method("money.setPayroll", "money.manage_payroll", true),
    method("accounts.create", "accounts.manage", true),
    method("accounts.addMember", "accounts.manage", true),
    method("accounts.setRole", "accounts.manage", true),
    method("accounts.removeMember", "accounts.manage", true),
    method("accounts.deposit", "accounts.move", true),
    method("accounts.withdraw", "accounts.move", true),
    method("accounts.transfer", "accounts.move", true),
    method("accounts.list", "money.read", false),
    method("accounts.get", "money.read", false),
    method("accounts.history", "money.read", false),
    method("vehicle.setPlate", "vehicle.plate", true),
    method("vehicle.deregister", "vehicle.deregister", true),
    method("vehicles.listByOwner", "vehicle.read", false),
    method("vehicles.listOut", "vehicle.read", false),
    // Invoices a resource issues and cancels itself.
    method("invoice.createAny", "invoice.send_any", true),
    method("invoice.cancelAny", "invoice.send_any", true),
    // Pay, charge and balance of any character or group.
    method("money.payAny", "money.pay_any", true),
    method("money.chargeAny", "money.charge_any", true),
    method("money.balanceAny", "money.read_any", false),
    method("vehicle.registerAny", "vehicle.register_any", true),
    method("vehicle.transferAny", "vehicle.transfer_any", true),
    method("inventory.grantTo", "inventory.grant_container", true),
    method("inventory.takeFrom", "inventory.take_container", true),
    method("inventory.listContainer", "inventory.read_container", false),
];

/// Resource-level calls without an actor: their `call` frame carries no
/// `sessionId` or `generation`, and every other method's frame carries both,
/// except [`EITHER_METHODS`].
pub const RESOURCE_METHODS: &[&str] = &[
    "inventory.drops",
    "inventory.catalog",
    "character.lookup",
    "moderation.check",
    "vehicle.get",
    "data.getShared",
    "data.listShared",
    "data.setShared",
    "groups.membersAny",
    "groups.assignAny",
    "groups.removeAny",
    "groups.setPrimaryAny",
    "groups.catalog",
    "licenses.list",
    "licenses.check",
    "moderation.banAny",
    "character.rename",
    "character.forceDelete",
    "character.setSlots",
    "stash.define",
    "stash.remove",
    "money.setPayroll",
    "vehicle.setPlate",
    "vehicle.deregister",
    "vehicles.listByOwner",
    "vehicles.listOut",
    "invoice.createAny",
    "invoice.cancelAny",
    "money.payAny",
    "money.chargeAny",
    "money.balanceAny",
    "vehicle.transferAny",
    "inventory.grantTo",
    "inventory.takeFrom",
    "inventory.listContainer",
    "vehicle.registerAny",
];

/// Receipt lookups take either shape: with a session for its actor's
/// operations, without one for the resource's own resource-level writes.
/// A licence change takes either shape too: with a session, the actor's;
/// without one, the resource's (which needs `licenses.manage`).
/// `vehicle.setStored` without a session is the `vehicle.store_any`
/// resource's, `vehicle.setProps` without one the `vehicle.update_any`
/// resource's.
pub const EITHER_METHODS: &[&str] = &[
    "operation.get",
    "operation.resolve",
    "licenses.issue",
    "licenses.suspend",
    "licenses.revoke",
    "vehicle.setStored",
    "vehicle.setProps",
];

/// The ordered read of one field: it needs that field's read grant.
pub const READ_FRESH: &str = "readFresh";

/// Each projected field and the read grant covering it.
pub const FIELDS: &[(&str, &str)] = &[
    ("profile", "profile.read"),
    ("session", "session.read"),
    ("job", "groups.read"),
    ("groups", "groups.read"),
    ("balance", "money.read"),
    ("inventory", "inventory.read"),
    ("status", "status.read"),
    ("accounts", "money.read"),
    ("primaries", "groups.read"),
    // The character's licences.
    ("licenses", "licenses.read"),
];
