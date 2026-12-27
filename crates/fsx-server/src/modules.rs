// SPDX-License-Identifier: GPL-3.0-only
//! The module and capability catalog and its dependency graph.

use std::collections::{BTreeMap, BTreeSet};

/// An official module compiled with the core.
#[derive(Clone, Copy, Debug)]
pub struct Module {
    pub name: &'static str,
    pub requires: &'static [&'static str],
    /// False until this build implements the module. Enabling an
    /// unimplemented module fails startup: no partially ready installation.
    pub implemented: bool,
}

/// Module ownership and dependencies.
pub const MODULES: &[Module] = &[
    Module {
        name: "identity",
        requires: &[],
        implemented: true,
    },
    Module {
        name: "groups",
        requires: &["identity"],
        implemented: true,
    },
    Module {
        name: "economy",
        requires: &["identity"],
        implemented: true,
    },
    Module {
        name: "inventory",
        requires: &["identity"],
        implemented: true,
    },
    Module {
        name: "shop",
        requires: &["economy", "inventory"],
        implemented: true,
    },
    Module {
        name: "status",
        requires: &["identity"],
        implemented: true,
    },
    Module {
        name: "vehicles",
        requires: &["identity"],
        implemented: true,
    },
];

/// A grantable capability and the module that provides it.
#[derive(Clone, Copy, Debug)]
pub struct Capability {
    pub name: &'static str,
    pub module: &'static str,
    /// Submits durable operations, so receipt access is required with it.
    pub durable: bool,
}

/// Every grant and the module that owns it. Receipt access belongs to the
/// kernel and is provided with `identity`, which every installation enables.
pub const CAPABILITIES: &[Capability] = &[
    Capability {
        name: "operation.read",
        module: "identity",
        durable: false,
    },
    Capability {
        name: "operation.resolve",
        module: "identity",
        durable: false,
    },
    Capability {
        name: "profile.read",
        module: "identity",
        durable: false,
    },
    Capability {
        name: "character.select",
        module: "identity",
        durable: false,
    },
    Capability {
        name: "character.create",
        module: "identity",
        durable: true,
    },
    Capability {
        name: "character.delete",
        module: "identity",
        durable: true,
    },
    Capability {
        name: "profile.lookup",
        module: "identity",
        durable: false,
    },
    Capability {
        name: "data.read",
        module: "identity",
        durable: false,
    },
    Capability {
        name: "data.write",
        module: "identity",
        durable: true,
    },
    Capability {
        name: "data.read_any",
        module: "identity",
        durable: false,
    },
    Capability {
        name: "data.write_any",
        module: "identity",
        durable: false,
    },
    // The world data store, resource-level.
    Capability {
        name: "data.read_shared",
        module: "identity",
        durable: false,
    },
    Capability {
        name: "data.write_shared",
        module: "identity",
        durable: true,
    },
    Capability {
        name: "session.read",
        module: "identity",
        durable: false,
    },
    Capability {
        name: "session.write",
        module: "identity",
        durable: true,
    },
    Capability {
        name: "moderation.ban",
        module: "identity",
        durable: true,
    },
    Capability {
        name: "moderation.read",
        module: "identity",
        durable: false,
    },
    // Licences, anti-cheat bans, character events and admin, account data.
    Capability {
        name: "licenses.read",
        module: "identity",
        durable: false,
    },
    Capability {
        name: "licenses.issue",
        module: "identity",
        durable: true,
    },
    Capability {
        name: "licenses.manage",
        module: "identity",
        durable: false,
    },
    Capability {
        name: "moderation.ban_any",
        module: "identity",
        durable: true,
    },
    Capability {
        name: "character.events",
        module: "identity",
        durable: false,
    },
    Capability {
        name: "character.admin",
        module: "identity",
        durable: true,
    },
    Capability {
        name: "data.read_account",
        module: "identity",
        durable: false,
    },
    Capability {
        name: "data.write_account",
        module: "identity",
        durable: true,
    },
    Capability {
        name: "groups.read",
        module: "groups",
        durable: false,
    },
    Capability {
        name: "groups.duty",
        module: "groups",
        durable: false,
    },
    Capability {
        name: "groups.primary",
        module: "groups",
        durable: true,
    },
    Capability {
        name: "groups.manage",
        module: "groups",
        durable: true,
    },
    // Staff tools, resource-level and without a manager actor.
    Capability {
        name: "groups.read_any",
        module: "groups",
        durable: false,
    },
    Capability {
        name: "groups.manage_any",
        module: "groups",
        durable: true,
    },
    Capability {
        name: "money.read",
        module: "economy",
        durable: false,
    },
    Capability {
        name: "money.transfer",
        module: "economy",
        durable: true,
    },
    Capability {
        name: "money.move",
        module: "economy",
        durable: true,
    },
    Capability {
        name: "money.pay",
        module: "economy",
        durable: true,
    },
    Capability {
        name: "money.charge",
        module: "economy",
        durable: true,
    },
    Capability {
        name: "invoice.send",
        module: "economy",
        durable: true,
    },
    Capability {
        name: "invoice.pay",
        module: "economy",
        durable: true,
    },
    // Resource-issued invoices (rent, scripted fines).
    Capability {
        name: "invoice.send_any",
        module: "economy",
        durable: true,
    },
    // Resource-level money.
    Capability {
        name: "money.pay_any",
        module: "economy",
        durable: true,
    },
    Capability {
        name: "money.charge_any",
        module: "economy",
        durable: true,
    },
    Capability {
        name: "money.read_any",
        module: "economy",
        durable: false,
    },
    Capability {
        name: "vehicle.transfer_any",
        module: "vehicles",
        durable: true,
    },
    Capability {
        name: "vehicle.register_any",
        module: "vehicles",
        durable: true,
    },
    Capability {
        name: "vehicle.update_any",
        module: "vehicles",
        durable: false,
    },
    Capability {
        name: "inventory.grant_container",
        module: "inventory",
        durable: true,
    },
    Capability {
        name: "inventory.take_container",
        module: "inventory",
        durable: true,
    },
    Capability {
        name: "inventory.read_container",
        module: "inventory",
        durable: false,
    },
    Capability {
        name: "inventory.read",
        module: "inventory",
        durable: false,
    },
    Capability {
        name: "inventory.move",
        module: "inventory",
        durable: true,
    },
    Capability {
        name: "inventory.transfer",
        module: "inventory",
        durable: true,
    },
    Capability {
        name: "inventory.drop",
        module: "inventory",
        durable: true,
    },
    Capability {
        name: "inventory.give",
        module: "inventory",
        durable: true,
    },
    Capability {
        name: "inventory.use",
        module: "inventory",
        durable: true,
    },
    Capability {
        name: "inventory.grant",
        module: "inventory",
        durable: true,
    },
    Capability {
        name: "inventory.take",
        module: "inventory",
        durable: true,
    },
    Capability {
        name: "inventory.metadata",
        module: "inventory",
        durable: true,
    },
    Capability {
        name: "shop.read",
        module: "shop",
        durable: false,
    },
    Capability {
        name: "shop.buy",
        module: "shop",
        durable: true,
    },
    Capability {
        name: "status.read",
        module: "status",
        durable: false,
    },
    Capability {
        name: "status.adjust",
        module: "status",
        durable: true,
    },
    Capability {
        name: "vehicle.read",
        module: "vehicles",
        durable: false,
    },
    Capability {
        name: "vehicle.register",
        module: "vehicles",
        durable: true,
    },
    Capability {
        name: "vehicle.store",
        module: "vehicles",
        durable: true,
    },
    Capability {
        name: "vehicle.store_any",
        module: "vehicles",
        durable: false,
    },
    Capability {
        name: "vehicle.update",
        module: "vehicles",
        durable: true,
    },
    Capability {
        name: "vehicle.transfer",
        module: "vehicles",
        durable: true,
    },
    Capability {
        name: "vehicle.keys",
        module: "vehicles",
        durable: true,
    },
    Capability {
        name: "inventory.capacity",
        module: "inventory",
        durable: true,
    },
    Capability {
        name: "stash.manage",
        module: "inventory",
        durable: true,
    },
    Capability {
        name: "money.manage_payroll",
        module: "economy",
        durable: true,
    },
    Capability {
        name: "accounts.manage",
        module: "economy",
        durable: true,
    },
    Capability {
        name: "accounts.move",
        module: "economy",
        durable: true,
    },
    Capability {
        name: "vehicle.plate",
        module: "vehicles",
        durable: true,
    },
    Capability {
        name: "vehicle.deregister",
        module: "vehicles",
        durable: true,
    },
];

/// Receipt access required alongside any durable grant.
pub const RECEIPT_GRANTS: [&str; 2] = ["operation.read", "operation.resolve"];

pub fn module(name: &str) -> Option<&'static Module> {
    MODULES.iter().find(|m| m.name == name)
}

pub fn capability(name: &str) -> Option<&'static Capability> {
    CAPABILITIES.iter().find(|c| c.name == name)
}

/// A graph node: a name and the names it requires.
pub trait Node {
    fn name(&self) -> &str;
    fn requires(&self) -> &[&str];
}

impl Node for Module {
    fn name(&self) -> &str {
        self.name
    }
    fn requires(&self) -> &[&str] {
        self.requires
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum GraphError {
    Missing { node: String, requires: String },
    Cycle(Vec<String>),
}

impl std::fmt::Display for GraphError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GraphError::Missing { node, requires } => {
                write!(f, "module {node} requires {requires}, which is not enabled")
            }
            GraphError::Cycle(path) => write!(f, "module dependency cycle: {}", path.join(" -> ")),
        }
    }
}

/// Order `nodes` so every node follows what it requires; ties break by name.
/// Reports a missing requirement or the path of a cycle.
pub fn order<N: Node>(nodes: &[N]) -> Result<Vec<String>, GraphError> {
    let by_name: BTreeMap<&str, &N> = nodes.iter().map(|n| (n.name(), n)).collect();
    for n in nodes {
        for r in n.requires() {
            if !by_name.contains_key(r) {
                return Err(GraphError::Missing {
                    node: n.name().to_owned(),
                    requires: (*r).to_owned(),
                });
            }
        }
    }
    let mut done: BTreeSet<&str> = BTreeSet::new();
    let mut out = Vec::new();
    // Each pass emits every node whose requirements are done, by name.
    while done.len() < by_name.len() {
        let ready: Vec<&str> = by_name
            .iter()
            .filter(|(name, n)| {
                !done.contains(*name) && n.requires().iter().all(|r| done.contains(r))
            })
            .map(|(name, _)| *name)
            .collect();
        if ready.is_empty() {
            return Err(GraphError::Cycle(cycle(&by_name, &done)));
        }
        for name in ready {
            done.insert(name);
            out.push(name.to_owned());
        }
    }
    Ok(out)
}

/// Walk requirements from the first unfinished node until a name repeats.
fn cycle<N: Node>(by_name: &BTreeMap<&str, &N>, done: &BTreeSet<&str>) -> Vec<String> {
    let mut path: Vec<&str> = Vec::new();
    let mut at = by_name.keys().find(|n| !done.contains(*n)).copied();
    while let Some(name) = at {
        if let Some(i) = path.iter().position(|p| *p == name) {
            let mut cycle: Vec<String> = path[i..].iter().map(|s| (*s).to_owned()).collect();
            cycle.push(name.to_owned());
            return cycle;
        }
        path.push(name);
        at = by_name[name]
            .requires()
            .iter()
            .find(|r| !done.contains(*r))
            .copied();
    }
    path.iter().map(|s| (*s).to_owned()).collect()
}
