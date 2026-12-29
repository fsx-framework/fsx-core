// SPDX-License-Identifier: GPL-3.0-only
//! The adapter's own settings in `[adapter]`.
//!
//! The core does not act on them. It validates them with the rest of the
//! configuration and hands them to an adapter whose hello `accepts`
//! `adapter`, as the welcome's `adapter` object: the client SDK's fields,
//! the ACE principals switch and the connection gate. The adapter reads
//! nothing of them from FXServer, so the configuration stays the one
//! source of truth and changes with a controlled restart like the rest.

use crate::config::{Config, ConfigError, Resource};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// The fields a client may hold of its own player (client SDK, `inventory`).
/// A field of a module this build does not have is simply never present.
pub const CLIENT_FIELDS: &[&str] = &[
    "profile",
    "job",
    "groups",
    "balance",
    "accounts",
    "status",
    "session",
    "inventory",
    // The player's own licences.
    "licenses",
];
/// The adapter calls `moderation.check` as its own resource.
pub const SELF: &str = "fsx_core";
/// The grant `moderation.check` needs.
pub const CHECK_GRANT: &str = "moderation.read";

/// `[adapter]` settings for the adapter itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Extensions {
    /// Own-player fields pushed to the client SDK; empty pushes none.
    pub client_fields: Vec<String>,
    /// `fsx.group.*`, `fsx.job.*` and `fsx.staff.*` ACE principals.
    pub ace_principals: bool,
    /// Defer each connection and refuse a banned account.
    pub ban_check: bool,
    /// Admit a connection, with a warning, when the core is unreachable.
    pub ban_check_fail_open: bool,
    /// Let the adapter answer simple changes from its live copy and hand
    /// them to the core right after. On unless the owner says no.
    #[serde(skip_serializing_if = "is_on")]
    pub quick_calls: bool,
}

fn is_on(value: &bool) -> bool {
    *value
}

impl Extensions {
    /// The settings of a config without any of these keys.
    pub fn is_default(&self) -> bool {
        self.client_fields.is_empty()
            && self.ace_principals
            && !self.ban_check
            && !self.ban_check_fail_open
            && self.quick_calls
    }
}

/// Validate the optional keys; defaults: no client fields, principals on,
/// gate off, quick calls on.
pub fn extensions(
    client_fields: Option<Vec<String>>,
    ace_principals: Option<bool>,
    ban_check: Option<bool>,
    ban_check_fail_open: Option<bool>,
    quick_calls: Option<bool>,
) -> Result<Extensions, ConfigError> {
    let fields = client_fields.unwrap_or_default();
    for (i, f) in fields.iter().enumerate() {
        if !CLIENT_FIELDS.contains(&f.as_str()) {
            return Err(ConfigError(format!(
                "adapter.client_fields: unknown field {f:.32}; known are {}",
                CLIENT_FIELDS.join(", ")
            )));
        }
        if fields[..i].contains(f) {
            return Err(ConfigError(format!(
                "adapter.client_fields: {f} is listed twice"
            )));
        }
    }
    let ban_check = ban_check.unwrap_or(false);
    let ban_check_fail_open = ban_check_fail_open.unwrap_or(false);
    if ban_check_fail_open && !ban_check {
        return Err(ConfigError(
            "adapter.ban_check_fail_open needs ban_check = true".into(),
        ));
    }
    Ok(Extensions {
        client_fields: fields,
        ace_principals: ace_principals.unwrap_or(true),
        ban_check,
        ban_check_fail_open,
        quick_calls: quick_calls.unwrap_or(true),
    })
}

/// Whether the resource `fsx_core` holds the grant `moderation.check` needs.
pub fn moderation_check(resources: &BTreeMap<String, Resource>) -> bool {
    resources
        .get(SELF)
        .is_some_and(|r| r.grants.contains(CHECK_GRANT))
}

/// The gate checks every connection with `moderation.check`, so it needs
/// the grant; without it every connection would be refused at runtime.
pub fn check_gate(
    ext: &Extensions,
    resources: &BTreeMap<String, Resource>,
) -> Result<(), ConfigError> {
    if ext.ban_check && !moderation_check(resources) {
        return Err(ConfigError(format!(
            "adapter.ban_check needs [resources.{SELF}] with the {CHECK_GRANT} grant"
        )));
    }
    Ok(())
}

/// The welcome's `adapter` object for an adapter that accepts it.
pub fn welcome(cfg: &Config) -> Value {
    let mut value = settings(&cfg.adapter.ext, &cfg.resources);
    if cfg.adapter.ext.quick_calls {
        value["quick"] = quick(cfg);
    }
    value
}

fn settings(ext: &Extensions, resources: &BTreeMap<String, Resource>) -> Value {
    json!({
        "clientFields": ext.client_fields,
        "acePrincipals": ext.ace_principals,
        "banCheck": ext.ban_check,
        "banCheckFailOpen": ext.ban_check_fail_open,
        "moderationCheck": moderation_check(resources),
    })
}

/// What the adapter needs to decide as the core does.
fn quick(cfg: &Config) -> Value {
    let rate = cfg.limits.rates.actor_mutations;
    let of_resource = cfg.limits.rates.resource_mutations;
    let mut value = json!({
        "perSecond": rate.per_s, "burst": rate.burst,
        "resource": {"perSecond": of_resource.per_s, "burst": of_resource.burst},
    });
    if let Some(economy) = &cfg.economy {
        let kinds = &cfg.money.money.kinds;
        let floors: serde_json::Map<String, Value> = kinds
            .iter()
            .map(|k| (k.id.as_str().to_owned(), k.floor.to_string().into()))
            .collect();
        value["floors"] = floors.into();
        value["defaultKind"] = kinds.default_kind().as_str().into();
        value["currency"] = economy.currency.as_str().into();
    }
    value
}
