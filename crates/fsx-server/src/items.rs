// SPDX-License-Identifier: GPL-3.0-only
//! Unique items, weapons and resource issuance at the server boundary:
//! `[items.<id>] unique` and `[items.<id>.weapon]`, each resource's
//! `[resources.<name>.budgets]` `grant_items_per_hour`, and the exact input
//! of `inventory.grant`, `inventory.take` and `inventory.setMetadata`.
//!
//! A grant finds the resource's hourly budget for its item here, before any
//! work is queued: an item without a budget entry is `FORBIDDEN`, an
//! unknown item `INVALID_ARGUMENT`. Metadata is for unique items only, and
//! its reference weapon keys (`serial`, `ammo`, `components`,
//! `durability`) have their documented types on every item.

use crate::config::{Config, ConfigError, Resource};
use fsx_core::executor::{At, Command, ItemCommand};
use fsx_core::outcome::Refusal;
use fsx_domain::inventory::{ContainerLimits, ContainerSlot, ContainerVersion, ItemId};
use fsx_domain::items::{
    GrantItems, InputError, ItemInstanceId, ItemReason, MAX_UNIQUE_GRANT, Metadata, SetMetadata,
    TakeItems, Weapon, weapon_hash,
};
use fsx_domain::items_ext::{SetBagLimit, TakeItem};
use fsx_domain::vehicles_ext::RegisterBudget;
use fsx_protocol::{Object, Value};
use fsx_types::{CharacterId, ErrorCode, OperationId, Quantity, ResourceName};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

fn fail<T>(msg: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(msg.into()))
}

pub(crate) fn invalid(message: &'static str) -> Refusal {
    Refusal::new(ErrorCode::InvalidArgument, message)
}

/// The most units one budget entry allows per hour.
pub const MAX_BUDGET: u32 = 100_000;

/// `[items.<id>.weapon]`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawWeapon {
    hash: String,
    #[serde(default)]
    ammo_item: Option<String>,
    #[serde(default)]
    throwable: Option<bool>,
}

/// One weapon as configured and published in the catalog.
#[derive(Clone, Debug, Serialize)]
pub struct WeaponConfig {
    pub hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ammo_item: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub throwable: bool,
}

/// Validate `[items.<id>.weapon]`: a `WEAPON_` hash, and an ammunition
/// item that is configured, fungible and not the weapon itself.
pub(crate) fn weapon(
    id: &ItemId,
    raw: RawWeapon,
    fungible: &dyn Fn(&str) -> Option<bool>,
) -> Result<(WeaponConfig, Weapon), ConfigError> {
    if !weapon_hash(&raw.hash) {
        return fail(format!(
            "items.{id}.weapon.hash must be WEAPON_ followed by up to 41 capitals, digits or _"
        ));
    }
    let ammo = match raw.ammo_item {
        None => None,
        Some(a) => {
            let ammo = ItemId::parse(&a)
                .map_err(|e| ConfigError(format!("items.{id}.weapon.ammo_item: {e}")))?;
            match fungible(ammo.as_str()) {
                None => {
                    return fail(format!(
                        "items.{id}.weapon.ammo_item: {ammo} is not a configured item"
                    ));
                }
                Some(false) => {
                    return fail(format!(
                        "items.{id}.weapon.ammo_item: {ammo} is unique; ammunition is fungible"
                    ));
                }
                Some(true) if ammo == *id => {
                    return fail(format!(
                        "items.{id}.weapon.ammo_item names the weapon itself"
                    ));
                }
                Some(true) => Some(ammo),
            }
        }
    };
    let throwable = raw.throwable.unwrap_or(false);
    Ok((
        WeaponConfig {
            hash: raw.hash.clone(),
            ammo_item: ammo.as_ref().map(|a| a.as_str().to_owned()),
            throwable,
        },
        Weapon {
            hash: raw.hash,
            ammo_item: ammo,
            throwable,
        },
    ))
}

/// `[resources.<name>.budgets]`, the one table: hourly limits per item
/// (`grant_items_per_hour`) and per vehicle model (`vehicles_per_hour`), and
/// the money budget (`pay_per_hour` with `pay_per_call`, validated by
/// `money_ext::budgets`).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawBudgets {
    #[serde(default)]
    pub(crate) grant_items_per_hour: Option<BTreeMap<String, u32>>,
    #[serde(default)]
    pub(crate) vehicles_per_hour: Option<BTreeMap<String, u32>>,
    #[serde(default)]
    pub(crate) pay_per_hour: Option<String>,
    #[serde(default)]
    pub(crate) pay_per_call: Option<String>,
}

/// A resource's budgets as validated. Each part is omitted from the digest
/// input when empty, so a resource without budgets keeps its digest, and
/// the money part serializes as `pay_per_hour` and `pay_per_call`.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Budgets {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub grant_items_per_hour: BTreeMap<String, u32>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub vehicles_per_hour: BTreeMap<String, u32>,
    /// The `money.pay` budget, when configured.
    #[serde(flatten)]
    pub pay: Option<crate::money_ext::Budgets>,
}

impl Budgets {
    pub fn is_empty(&self) -> bool {
        self.grant_items_per_hour.is_empty()
            && self.vehicles_per_hour.is_empty()
            && self.pay.is_none()
    }
}

/// Validate a resource's budgets: each needs the grant it limits, keys are
/// catalog keys or models, and values are 0 to [`MAX_BUDGET`]; the money
/// budget follows `money_ext::budgets`. Item keys
/// are checked against the catalog by [`check_budget_items`].
pub(crate) fn budgets(
    name: &str,
    raw: Option<RawBudgets>,
    grants: &BTreeSet<String>,
) -> Result<Budgets, ConfigError> {
    let Some(raw) = raw else {
        return Ok(Budgets::default());
    };
    let mut out = Budgets {
        pay: crate::money_ext::budgets(name, grants, raw.pay_per_hour, raw.pay_per_call)?,
        ..Budgets::default()
    };
    let tables = [
        (
            "grant_items_per_hour",
            &["inventory.grant", "inventory.grant_container"][..],
            raw.grant_items_per_hour,
            &mut out.grant_items_per_hour,
        ),
        (
            "vehicles_per_hour",
            &["vehicle.register", "vehicle.register_any"][..],
            raw.vehicles_per_hour,
            &mut out.vehicles_per_hour,
        ),
    ];
    for (key, any_of, table, into) in tables {
        let Some(table) = table else { continue };
        if !any_of.iter().any(|g| grants.contains(*g)) {
            return fail(format!(
                "resources.{name}.budgets.{key} needs the {} grant",
                any_of.join(" grant or the ")
            ));
        }
        for (subject, n) in table {
            let ok = if key == "grant_items_per_hour" {
                ItemId::parse(&subject).is_ok()
            } else {
                subject == RegisterBudget::TOTAL
                    || fsx_domain::vehicles::Model::parse(&subject).is_ok()
            };
            if !ok {
                return fail(format!(
                    "resources.{name}.budgets.{key}: keys are catalog keys or models of a-z 0-9 _, or * for vehicles"
                ));
            }
            if n > MAX_BUDGET {
                return fail(format!(
                    "resources.{name}.budgets.{key}.{subject} must be from 0 to {MAX_BUDGET}"
                ));
            }
            into.insert(subject, n);
        }
    }
    Ok(out)
}

/// Every item a grant budget names is configured.
pub(crate) fn check_budget_items(
    resources: &BTreeMap<String, Resource>,
    inventory: Option<&crate::inventory::InventoryConfig>,
) -> Result<(), ConfigError> {
    for (name, r) in resources {
        for item in r.budgets.grant_items_per_hour.keys() {
            if !inventory.is_some_and(|i| i.items.contains_key(item)) {
                return fail(format!(
                    "resources.{name}.budgets.grant_items_per_hour: {item} is not a configured item"
                ));
            }
        }
    }
    Ok(())
}

/// A wire value as plain JSON; `None` for a null anywhere.
pub(crate) fn plain(v: &Value) -> Option<serde_json::Value> {
    Some(match v {
        Value::Null => return None,
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Int(n) => serde_json::Value::from(*n),
        Value::Str(s) => serde_json::Value::String(s.clone()),
        Value::Arr(items) => {
            serde_json::Value::Array(items.iter().map(plain).collect::<Option<Vec<_>>>()?)
        }
        Value::Obj(o) => serde_json::Value::Object(
            o.iter()
                .map(|(k, v)| Some((k.to_owned(), plain(v)?)))
                .collect::<Option<serde_json::Map<_, _>>>()?,
        ),
    })
}

/// `metadata`: a bounded object whose reference weapon keys are typed.
pub(crate) fn metadata(v: &Value) -> Result<Metadata, Refusal> {
    let m = plain(v)
        .ok_or(InputError::Metadata)
        .and_then(Metadata::new)
        .and_then(|m| m.check_weapon().map(|()| m));
    m.map_err(|e| match e {
        InputError::MetadataSize => invalid("metadata must be at most 1024 bytes of JSON"),
        InputError::Weapon => invalid(
            "metadata: serial is a string of 1-32, ammo an integer, components an array of strings, durability 0-100",
        ),
        _ => invalid(
            "metadata is an object with keys of a-z 0-9 _, values strings, integers, booleans or one level of arrays and objects of them",
        ),
    })
}

pub(crate) fn instance(input: &Object) -> Result<Option<ItemInstanceId>, Refusal> {
    match input.get("instanceId") {
        None => Ok(None),
        Some(Value::Str(s)) => ItemInstanceId::parse(s).map(Some).map_err(|_| {
            invalid("instanceId must be 1-64 letters, digits, underscores or hyphens")
        }),
        Some(_) => Err(invalid("instanceId must be a string")),
    }
}

pub(crate) fn fields(input: &Object, allowed: &[&str], required: &[&str]) -> Result<(), Refusal> {
    if input.keys().any(|k| !allowed.contains(&k)) {
        return Err(invalid("unknown input field"));
    }
    if required.iter().any(|f| input.get(f).is_none()) {
        return Err(invalid("a required input field is missing"));
    }
    Ok(())
}

fn character(input: &Object) -> Result<Option<CharacterId>, Refusal> {
    match input.get("characterId") {
        None => Ok(None),
        Some(Value::Str(s)) => CharacterId::parse(s)
            .map(Some)
            .map_err(|_| invalid("characterId is not valid")),
        Some(_) => Err(invalid("characterId must be a string")),
    }
}

pub(crate) fn item(input: &Object) -> Result<ItemId, Refusal> {
    match input.get("itemId") {
        Some(Value::Str(s)) => ItemId::parse(s).map_err(|_| invalid("itemId is not a catalog key")),
        _ => Err(invalid("itemId must be a string")),
    }
}

pub(crate) fn quantity(input: &Object) -> Result<Quantity, Refusal> {
    match input.get("quantity") {
        Some(Value::Int(n)) => {
            Quantity::new(*n).map_err(|_| invalid("quantity must be an integer from 1 to 100"))
        }
        _ => Err(invalid("quantity must be an integer from 1 to 100")),
    }
}

pub(crate) fn slot(input: &Object) -> Result<ContainerSlot, Refusal> {
    match input.get("slot") {
        Some(Value::Int(n)) => {
            ContainerSlot::new(*n).map_err(|_| invalid("slot must be an integer from 1 to 64"))
        }
        _ => Err(invalid("slot must be an integer from 1 to 64")),
    }
}

fn expected(input: &Object) -> Result<ContainerVersion, Refusal> {
    match input.get("expectedVersion") {
        Some(Value::Str(s)) => ContainerVersion::parse(s)
            .map_err(|_| invalid("expectedVersion must be a positive decimal string")),
        _ => Err(invalid("expectedVersion must be a decimal string")),
    }
}

pub(crate) fn reason(input: &Object) -> Result<ItemReason, Refusal> {
    match input.get("reason") {
        Some(Value::Str(s)) => ItemReason::parse(s)
            .map_err(|_| invalid("reason must be 1-48 characters of a-z 0-9 . _ -")),
        _ => Err(invalid("reason must be a string")),
    }
}

/// The executor command for `inventory.grant`, `inventory.take` or
/// `inventory.setMetadata`, with its input validated. A grant's budget is
/// filled in by [`resolve`].
pub(crate) fn command(
    method: &str,
    at: At,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    let operation = operation.ok_or_else(|| invalid("operationId is required"));
    Ok(match method {
        "inventory.grant" => {
            fields(
                input,
                &["characterId", "itemId", "quantity", "metadata", "reason"],
                &["itemId", "quantity", "reason"],
            )?;
            let metadata = input.get("metadata").map(metadata).transpose()?;
            ItemCommand::Grant {
                input: GrantItems {
                    character: character(input)?,
                    item: item(input)?,
                    quantity: quantity(input)?,
                    metadata,
                    reason: reason(input)?,
                },
                at,
                resource,
                operation: operation?,
                budget: 0,
            }
        }
        "inventory.take" => {
            const REQUIRED: [&str; 5] = ["slot", "itemId", "quantity", "expectedVersion", "reason"];
            fields(
                input,
                &[
                    "characterId",
                    "slot",
                    "itemId",
                    "quantity",
                    "expectedVersion",
                    "reason",
                    "instanceId",
                ],
                &REQUIRED,
            )?;
            ItemCommand::Take {
                input: TakeItems {
                    character: character(input)?,
                    slot: slot(input)?,
                    item: item(input)?,
                    quantity: quantity(input)?,
                    expected: expected(input)?,
                    reason: reason(input)?,
                    instance: instance(input)?,
                },
                at,
                resource,
                operation: operation?,
            }
        }
        "inventory.setMetadata" => {
            const REQUIRED: [&str; 4] = ["slot", "instanceId", "metadata", "expectedVersion"];
            fields(
                input,
                &[
                    "characterId",
                    "slot",
                    "instanceId",
                    "metadata",
                    "expectedVersion",
                ],
                &REQUIRED,
            )?;
            ItemCommand::SetMetadata {
                input: SetMetadata {
                    character: character(input)?,
                    slot: slot(input)?,
                    instance: instance(input)?.ok_or_else(|| invalid("instanceId is required"))?,
                    metadata: input
                        .get("metadata")
                        .map(metadata)
                        .transpose()?
                        .ok_or_else(|| invalid("metadata is required"))?,
                    expected: expected(input)?,
                },
                at,
                resource,
                operation: operation?,
            }
        }
        // A take by item across slots, and bag limits.
        "inventory.takeItem" => {
            fields(
                input,
                &["characterId", "itemId", "quantity", "metadata", "reason"],
                &["itemId", "quantity", "reason"],
            )?;
            ItemCommand::TakeItem {
                input: TakeItem {
                    character: character(input)?,
                    item: item(input)?,
                    quantity: quantity(input)?,
                    metadata: input.get("metadata").map(metadata).transpose()?,
                    reason: reason(input)?,
                },
                at,
                resource,
                operation: operation?,
            }
        }
        "inventory.setBagLimit" => {
            fields(
                input,
                &["characterId", "slotLimit", "massLimitG"],
                &["slotLimit", "massLimitG"],
            )?;
            let n = |name| match input.get(name) {
                Some(Value::Int(n)) => Some(*n),
                _ => None,
            };
            let limits = n("slotLimit")
                .zip(n("massLimitG"))
                .and_then(|(s, m)| ContainerLimits::new(s, m).ok())
                .ok_or_else(|| invalid("slotLimit is 1 to 64 and massLimitG 1 to 1000000"))?;
            ItemCommand::SetBagLimit {
                input: SetBagLimit {
                    character: character(input)?,
                    limits,
                },
                at,
                resource,
                operation: operation?,
            }
        }
        _ => return Err(Refusal::new(ErrorCode::Unsupported, "unknown method")),
    }
    .into())
}

/// A grant's budget from the resource's `grant_items_per_hour`, after
/// checking it against the catalog: an unknown item is `INVALID_ARGUMENT`,
/// metadata on a fungible item and more than [`MAX_UNIQUE_GRANT`] units of
/// a unique item are `INVALID_ARGUMENT`, and an item without a budget entry
/// is `FORBIDDEN`.
pub(crate) fn grant_budget(
    input: &GrantItems,
    resource: Option<&Resource>,
    cfg: &Config,
) -> Result<u32, Refusal> {
    let unique = cfg
        .inventory
        .as_ref()
        .and_then(|i| i.items.get(input.item.as_str()))
        .map(|i| i.unique)
        .ok_or_else(|| invalid("unknown item"))?;
    if !unique && input.metadata.is_some() {
        return Err(invalid("metadata is for unique items only"));
    }
    if unique && input.quantity.get() > MAX_UNIQUE_GRANT {
        return Err(invalid("a grant of a unique item is at most 16 units"));
    }
    resource
        .and_then(|r| r.budgets.grant_items_per_hour.get(input.item.as_str()))
        .copied()
        .ok_or(Refusal::new(
            ErrorCode::Forbidden,
            "the resource has no grant budget for this item",
        ))
}

/// Fill an `inventory.grant`'s budget ([`grant_budget`]). Other commands
/// pass unchanged.
pub(crate) fn resolve(
    command: Command,
    resource: Option<&Resource>,
    cfg: &Config,
) -> Result<Command, Refusal> {
    let Command::Items(c) = command else {
        return Ok(command);
    };
    let ItemCommand::Grant {
        at,
        resource: name,
        operation,
        input,
        ..
    } = *c
    else {
        return Ok(Command::Items(c));
    };
    let budget = grant_budget(&input, resource, cfg)?;
    Ok(ItemCommand::Grant {
        at,
        resource: name,
        operation,
        input,
        budget,
    }
    .into())
}
