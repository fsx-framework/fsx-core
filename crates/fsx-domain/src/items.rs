// SPDX-License-Identifier: GPL-3.0-only
//! Unique items, weapons and resource issuance.
//!
//! An item defined with `unique = true` (and a stack limit of 1) holds one
//! **instance** per unit: an opaque [`ItemInstanceId`] and a bounded
//! [`Metadata`] object. An instance keeps its ID and metadata wherever it
//! moves; issuance mints it, a removal ends it. Fungible items are
//! unchanged.
//!
//! [`GrantItems`], [`TakeItems`] and [`SetMetadata`] are the inputs of
//! `inventory.grant`, `inventory.take` and `inventory.setMetadata`, each
//! with its canonical tuple for receipt equality. Their plans reuse the
//! placement and removal rules of [`crate::inventory`].
//!
//! JSON here is canonical: objects with sorted keys, compact, no floats,
//! no negative numbers (the wire carries none) and no nulls. Sizes are
//! measured on that encoding, which is exactly what a result embeds.

use crate::inventory::{Change, ContainerSlot, ContainerVersion, Contents, ItemId, ItemSpec};
use fsx_types::{CharacterId, MAX_WIRE_INT, Quantity, ReceiptReason};
use serde_json::Value;
use std::fmt;

/// Command schema versions recorded in receipts.
pub const GRANT_VERSION: &str = "1.0";
pub const TAKE_VERSION: &str = "1.0";
pub const METADATA_VERSION: &str = "1.0";
/// The largest metadata object, in bytes of its canonical encoding.
pub const MAX_METADATA_BYTES: usize = 1024;
/// The longest metadata key.
pub const MAX_METADATA_KEY: usize = 32;
/// The longest grant or take reason.
pub const MAX_REASON: usize = 48;
/// The most units of a unique item one grant mints: each instance's ID is
/// in the result, which must fit one receipt of an `operation.recent` page.
pub const MAX_UNIQUE_GRANT: u32 = 16;
/// The prefix of a minted instance ID.
pub const INSTANCE_PREFIX: &str = "inst_";

/// Why an items input was refused before execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputError {
    Instance,
    Metadata,
    MetadataSize,
    Weapon,
    Reason,
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            InputError::Instance => "instanceId must be 1-64 letters, digits, underscores or hyphens",
            InputError::Metadata => {
                "metadata is an object with keys of 1-32 characters of a-z 0-9 _, values strings, integers, booleans or one level of arrays and objects of them"
            }
            InputError::MetadataSize => "metadata must be at most 1024 bytes of JSON",
            InputError::Weapon => {
                "weapon metadata: serial is a string of 1-32, ammo an integer, components an array of strings, durability 0-100"
            }
            InputError::Reason => "reason must be 1-48 characters of a-z 0-9 . _ -",
        })
    }
}

impl std::error::Error for InputError {}

/// One unique item unit's opaque ID: a token of 1–64 ASCII letters,
/// digits, underscores or hyphens. Minted IDs are `inst_` and 32 hex.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ItemInstanceId(String);

impl ItemInstanceId {
    pub fn parse(text: &str) -> Result<ItemInstanceId, InputError> {
        fsx_types::check_token("instanceId", text).map_err(|_| InputError::Instance)?;
        Ok(ItemInstanceId(text.to_owned()))
    }

    /// The ID for 128 bits, as `inst_` and 32 lowercase hex digits.
    pub fn from_bits(bits: u128) -> ItemInstanceId {
        ItemInstanceId(format!("{INSTANCE_PREFIX}{bits:032x}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ItemInstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ItemInstanceId({})", self.0)
    }
}

impl fmt::Display for ItemInstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The canonical encoding of a JSON value: sorted keys, compact, strings
/// escaped as serde_json escapes them. Refuses floats, negatives and nulls.
pub fn canonical(v: &Value) -> Option<String> {
    let mut out = String::new();
    write_canonical(v, &mut out).then_some(out)
}

fn write_canonical(v: &Value, out: &mut String) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => {
            out.push_str(if *b { "true" } else { "false" });
            true
        }
        Value::Number(n) => match n.as_u64() {
            Some(n) if n <= u64::from(MAX_WIRE_INT) => {
                out.push_str(&n.to_string());
                true
            }
            _ => false,
        },
        Value::String(s) => {
            out.push_str(&Value::String(s.clone()).to_string());
            true
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if !write_canonical(item, out) {
                    return false;
                }
            }
            out.push(']');
            true
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(k.clone()).to_string());
                out.push(':');
                if !write_canonical(&map[k], out) {
                    return false;
                }
            }
            out.push('}');
            true
        }
    }
}

fn metadata_key(k: &str) -> bool {
    !k.is_empty()
        && k.len() <= MAX_METADATA_KEY
        && k.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

fn scalar(v: &Value) -> bool {
    matches!(v, Value::String(_) | Value::Bool(_) | Value::Number(_))
}

/// An instance's metadata: a JSON object of at most 1 KiB canonical
/// encoding, keys of `a-z 0-9 _` (1–32), no nesting deeper than 2: a value
/// is a string, a non-negative integer, a boolean, or an array or object
/// of those (object keys by the same rule). No nulls.
#[derive(Clone, PartialEq, Eq)]
pub struct Metadata {
    value: Value,
    text: String,
}

impl Metadata {
    /// The empty object: what an instance holds without metadata.
    pub fn empty() -> Metadata {
        Metadata {
            value: Value::Object(serde_json::Map::new()),
            text: "{}".into(),
        }
    }

    pub fn new(value: Value) -> Result<Metadata, InputError> {
        let Value::Object(map) = &value else {
            return Err(InputError::Metadata);
        };
        for (k, v) in map {
            if !metadata_key(k) {
                return Err(InputError::Metadata);
            }
            let nested_ok = match v {
                Value::Array(items) => items.iter().all(scalar),
                Value::Object(inner) => inner.iter().all(|(k, v)| metadata_key(k) && scalar(v)),
                other => scalar(other),
            };
            if !nested_ok {
                return Err(InputError::Metadata);
            }
        }
        let text = canonical(&value).ok_or(InputError::Metadata)?;
        if text.len() > MAX_METADATA_BYTES {
            return Err(InputError::MetadataSize);
        }
        Ok(Metadata { value, text })
    }

    /// From its stored canonical text.
    pub fn parse(text: &str) -> Result<Metadata, InputError> {
        let value: Value = serde_json::from_str(text).map_err(|_| InputError::Metadata)?;
        Metadata::new(value)
    }

    pub fn value(&self) -> &Value {
        &self.value
    }

    /// The canonical encoding, as stored and compared.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The reference weapon keys, when present:
    /// `serial` a string of 1–32 bytes, `ammo` an integer, `components` an
    /// array of strings and `durability` an integer from 0 to 100.
    pub fn check_weapon(&self) -> Result<(), InputError> {
        let Value::Object(map) = &self.value else {
            return Err(InputError::Metadata);
        };
        let ok = map.iter().all(|(k, v)| match k.as_str() {
            "serial" => v.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 32),
            "ammo" => v.is_u64(),
            "components" => v.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
            "durability" => v.as_u64().is_some_and(|d| d <= 100),
            _ => true,
        });
        if ok { Ok(()) } else { Err(InputError::Weapon) }
    }
}

impl fmt::Debug for Metadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Metadata({})", self.text)
    }
}

/// A grant or take reason: 1–48 characters of `a-z 0-9 . _ -`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ItemReason(String);

impl ItemReason {
    pub fn parse(text: &str) -> Result<ItemReason, InputError> {
        let b = text.as_bytes();
        let ok = !b.is_empty()
            && b.len() <= MAX_REASON
            && b.iter().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
            });
        if ok {
            Ok(ItemReason(text.to_owned()))
        } else {
            Err(InputError::Reason)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A character in a canonical tuple: its ID or `null` for the actor.
fn character_intent(c: Option<&CharacterId>) -> String {
    c.map_or_else(|| "null".into(), |c| format!("\"{}\"", c.as_str()))
}

/// Validated `inventory.grant` input: issue `quantity` units of `item` into
/// a character's bag (the actor's by default), filled as purchases are. A
/// unique item mints one instance per unit, each with `metadata`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantItems {
    pub character: Option<CharacterId>,
    pub item: ItemId,
    pub quantity: Quantity,
    pub metadata: Option<Metadata>,
    pub reason: ItemReason,
}

impl GrantItems {
    /// The canonical tuple: command, schema version, then `characterId`
    /// (`null` for the actor), `itemId, quantity, metadata` (`null` when
    /// absent) and `reason`.
    pub fn intent(&self) -> String {
        format!(
            "[\"inventory.grant\",\"{GRANT_VERSION}\",{},\"{}\",{},{},\"{}\"]",
            character_intent(self.character.as_ref()),
            self.item.as_str(),
            self.quantity.get(),
            self.metadata.as_ref().map_or("null", Metadata::as_str),
            self.reason.as_str()
        )
    }

    /// Decide against the bag and the remaining hourly `budget` for this
    /// item. `BUDGET_EXCEEDED` when the grant does not fit the budget, then
    /// `NO_CAPACITY` when the units do not fit the bag. A unique item takes
    /// `instances` (one per unit), placed into empty slots in ascending
    /// order; a fungible one fills partial stacks first.
    pub fn plan(
        &self,
        bag: &Contents,
        spec: ItemSpec,
        budget: u64,
        instances: &[ItemInstanceId],
    ) -> Result<Vec<Change>, ReceiptReason> {
        if u64::from(self.quantity.get()) > budget {
            return Err(ReceiptReason::BudgetExceeded);
        }
        if spec.is_unique() {
            if instances.len() != self.quantity.get() as usize {
                return Err(ReceiptReason::NoCapacity);
            }
            bag.place_instances(&self.item, spec, instances)
        } else {
            bag.place(&self.item, spec, self.quantity.get())
        }
    }
}

/// Validated `inventory.take` input: remove units from one slot of a
/// character's bag (the actor's by default), with a removal movement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TakeItems {
    pub character: Option<CharacterId>,
    pub slot: ContainerSlot,
    pub item: ItemId,
    pub quantity: Quantity,
    pub expected: ContainerVersion,
    pub reason: ItemReason,
    /// For a unique stack: the instance the caller saw there.
    pub instance: Option<ItemInstanceId>,
}

impl TakeItems {
    /// The canonical tuple: command, schema version, then `characterId`
    /// (`null` for the actor), `slot, itemId, quantity, expectedVersion,
    /// reason` and, when given, `instanceId`.
    pub fn intent(&self) -> String {
        let mut s = format!(
            "[\"inventory.take\",\"{TAKE_VERSION}\",{},{},\"{}\",{},\"{}\",\"{}\"",
            character_intent(self.character.as_ref()),
            self.slot.get(),
            self.item.as_str(),
            self.quantity.get(),
            self.expected,
            self.reason.as_str()
        );
        if let Some(i) = &self.instance {
            s.push_str(&format!(",\"{}\"", i.as_str()));
        }
        s.push(']');
        s
    }

    /// Decide against the bag: `STATE_CHANGED` for a stale version,
    /// `LIMIT_EXCEEDED` for a slot beyond the bag, `STATE_CHANGED` for a
    /// slot without the item (or another instance than the one named),
    /// `OUT_OF_STOCK` for too few units. Returns the slot's change.
    pub fn plan(&self, bag: &Contents, version: ContainerVersion) -> Result<Change, ReceiptReason> {
        if version != self.expected {
            return Err(ReceiptReason::StateChanged);
        }
        if self.slot.get() > bag.limits().slot_limit() {
            return Err(ReceiptReason::LimitExceeded);
        }
        let Some(stack) = bag.stack(self.slot).filter(|s| s.item == self.item) else {
            return Err(ReceiptReason::StateChanged);
        };
        if self.instance.is_some() && stack.instance != self.instance {
            return Err(ReceiptReason::StateChanged);
        }
        let quantity = self.quantity.get();
        if stack.quantity < quantity {
            return Err(ReceiptReason::OutOfStock);
        }
        Ok(Change {
            slot: self.slot,
            item: self.item.clone(),
            before: stack.quantity,
            after: stack.quantity - quantity,
            instance: stack.instance.clone(),
        })
    }
}

/// Validated `inventory.setMetadata` input: replace the metadata of the
/// instance in one slot of a character's bag (the actor's by default).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetMetadata {
    pub character: Option<CharacterId>,
    pub slot: ContainerSlot,
    pub instance: ItemInstanceId,
    pub metadata: Metadata,
    pub expected: ContainerVersion,
}

impl SetMetadata {
    /// The canonical tuple: command, schema version, then `characterId`
    /// (`null` for the actor), `slot, instanceId, metadata,
    /// expectedVersion`.
    pub fn intent(&self) -> String {
        format!(
            "[\"inventory.setMetadata\",\"{METADATA_VERSION}\",{},{},\"{}\",{},\"{}\"]",
            character_intent(self.character.as_ref()),
            self.slot.get(),
            self.instance.as_str(),
            self.metadata.as_str(),
            self.expected
        )
    }

    /// Decide against the bag: `STATE_CHANGED` for a stale version,
    /// `LIMIT_EXCEEDED` for a slot beyond the bag and `STATE_CHANGED` when
    /// the slot does not hold that instance. Returns the item it holds.
    pub fn plan(&self, bag: &Contents, version: ContainerVersion) -> Result<ItemId, ReceiptReason> {
        if version != self.expected {
            return Err(ReceiptReason::StateChanged);
        }
        if self.slot.get() > bag.limits().slot_limit() {
            return Err(ReceiptReason::LimitExceeded);
        }
        match bag.stack(self.slot) {
            Some(s) if s.instance.as_ref() == Some(&self.instance) => Ok(s.item.clone()),
            _ => Err(ReceiptReason::StateChanged),
        }
    }
}

/// `[items.<id>.weapon]` as published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Weapon {
    /// `WEAPON_` and uppercase letters, digits or underscores, at most 48.
    pub hash: String,
    pub ammo_item: Option<ItemId>,
    pub throwable: bool,
}

/// A weapon hash: `WEAPON_` followed by 1–41 uppercase letters, digits or
/// underscores.
pub fn weapon_hash(text: &str) -> bool {
    text.len() <= 48
        && text.strip_prefix("WEAPON_").is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .bytes()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
        })
}
