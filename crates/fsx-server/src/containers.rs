// SPDX-License-Identifier: GPL-3.0-only
//! Stashes, drops and giving at the server boundary: the exact input of
//! `inventory.list` (with `container`), `inventory.transfer`,
//! `inventory.drop`, `inventory.give` and `inventory.drops`, the resource's
//! stash filter, the wire values, `inventory.catalog` from the configuration,
//! and the startup steps for stashes and drops.
//!
//! On the wire a position is three canonical decimal strings in metres to
//! the centimetre (`"-12.5"`), because wire 1.0 carries only non-negative
//! integers as JSON numbers; the SDK takes and gives numbers.

use crate::config::{Config, Resource};
use crate::containers_config::{DropsConfig, StashConfig};
use fsx_core::containers::{ContainerPage, DropView};
use fsx_core::executor::{At, Command, ContainerCommand};
use fsx_core::outcome::Refusal;
use fsx_domain::containers::{
    Bucket, Centimetres, ContainerRef, DropId, DropStack, GiveStack, Position, SeenVersion,
    StashId, TransferStack,
};
use fsx_domain::inventory::{ContainerSlot, ContainerVersion, ItemId};
use fsx_domain::vehicles::{VehicleId, VehiclePart};
use fsx_protocol::{Object, Value};
use fsx_types::{CharacterId, ErrorCode, OperationId, Quantity, ResourceName};
use serde_json::json;
use std::collections::BTreeMap;

/// Entries (items, then stashes) per `inventory.catalog` page: the page size,
/// well under the wire's 128 entries per array, and a page of the widest
/// stashes stays below the negotiated frame floor.
pub const CATALOG_PAGE: usize = 16;

fn invalid(message: &'static str) -> Refusal {
    Refusal::new(ErrorCode::InvalidArgument, message)
}

/// Exactly these fields, each of `required` present.
fn fields(input: &Object, allowed: &[&str], required: &[&str]) -> Result<(), Refusal> {
    if input.keys().any(|k| !allowed.contains(&k)) {
        return Err(invalid("unknown input field"));
    }
    if required.iter().any(|f| input.get(f).is_none()) {
        return Err(invalid("a required input field is missing"));
    }
    Ok(())
}

fn int(input: &Object, name: &str) -> Option<u32> {
    match input.get(name) {
        Some(Value::Int(n)) => Some(*n),
        _ => None,
    }
}

fn slot(input: &Object, name: &str) -> Result<ContainerSlot, Refusal> {
    int(input, name)
        .and_then(|n| ContainerSlot::new(n).ok())
        .ok_or_else(|| invalid("slots are integers from 1 to 64"))
}

fn item(input: &Object) -> Result<ItemId, Refusal> {
    match input.get("itemId") {
        Some(Value::Str(s)) => ItemId::parse(s).map_err(|_| invalid("itemId is not a catalog key")),
        _ => Err(invalid("itemId must be a string")),
    }
}

fn quantity(input: &Object) -> Result<Quantity, Refusal> {
    int(input, "quantity")
        .and_then(|n| Quantity::new(n).ok())
        .ok_or_else(|| invalid("quantity must be an integer from 1 to 100"))
}

fn version(input: &Object, name: &str) -> Result<ContainerVersion, Refusal> {
    match input.get(name) {
        Some(Value::Str(s)) => ContainerVersion::parse(s)
            .map_err(|_| invalid("a bag version is a positive canonical decimal string")),
        _ => Err(invalid("versions are decimal strings")),
    }
}

fn seen(input: &Object, name: &str) -> Result<SeenVersion, Refusal> {
    match input.get(name) {
        Some(Value::Str(s)) => {
            SeenVersion::parse(s).map_err(|_| invalid("a version is a canonical decimal string"))
        }
        _ => Err(invalid("versions are decimal strings")),
    }
}

pub(crate) fn cursor(input: &Object) -> Result<Option<String>, Refusal> {
    match input.get("cursor") {
        None => Ok(None),
        Some(Value::Str(s)) if !s.is_empty() && s.len() <= 96 => Ok(Some(s.clone())),
        _ => Err(invalid("cursor must be a short string")),
    }
}

/// A wire container reference: `{kind: "bag"}`, `{kind: "stash", id}`,
/// `{kind: "drop", id}` or `{kind: "vehicle", id, part}`, exactly. No
/// reference names another character.
pub(crate) fn container(v: Option<&Value>) -> Result<ContainerRef, Refusal> {
    let bad = || {
        invalid(
            "a container is {kind: bag}, {kind: stash, id}, {kind: drop, id} or {kind: vehicle, id, part}",
        )
    };
    let Some(Value::Obj(o)) = v else {
        return Err(bad());
    };
    let kind = match o.get("kind") {
        Some(Value::Str(k)) => k.as_str(),
        _ => return Err(bad()),
    };
    let id = || match o.get("id") {
        Some(Value::Str(s)) => Ok(s.as_str()),
        _ => Err(bad()),
    };
    match kind {
        "bag" => {
            fields(o, &["kind"], &["kind"]).map_err(|_| bad())?;
            Ok(ContainerRef::Bag)
        }
        "stash" => {
            fields(o, &["kind", "id"], &["kind", "id"]).map_err(|_| bad())?;
            StashId::parse(id()?)
                .map(ContainerRef::Stash)
                .map_err(|_| invalid("a stash ID is a catalog key"))
        }
        "drop" => {
            fields(o, &["kind", "id"], &["kind", "id"]).map_err(|_| bad())?;
            DropId::parse(id()?)
                .map(ContainerRef::Drop)
                .map_err(|_| invalid("a drop ID is drop_ followed by 16 lowercase hex digits"))
        }
        "vehicle" => {
            fields(o, &["kind", "id", "part"], &["kind", "id", "part"]).map_err(|_| bad())?;
            let part = match o.get("part") {
                Some(Value::Str(p)) => VehiclePart::parse(p)
                    .map_err(|_| invalid("a vehicle part is trunk or glovebox"))?,
                _ => return Err(bad()),
            };
            VehicleId::parse(id()?)
                .map(|v| ContainerRef::Vehicle(v, part))
                .map_err(|_| {
                    invalid("a vehicle ID is 1-64 letters, digits, underscores or hyphens")
                })
        }
        _ => Err(bad()),
    }
}

/// `{x, y, z}`: canonical decimal strings in metres, to the centimetre.
fn position(v: Option<&Value>) -> Result<Position, Refusal> {
    let bad = || {
        invalid(
            "position is {x, y, z}, each a decimal string of metres within 20000 to the centimetre",
        )
    };
    let Some(Value::Obj(o)) = v else {
        return Err(bad());
    };
    fields(o, &["x", "y", "z"], &["x", "y", "z"]).map_err(|_| bad())?;
    let axis = |name: &str| match o.get(name) {
        Some(Value::Str(s)) => Centimetres::parse(s).map_err(|_| bad()),
        _ => Err(bad()),
    };
    Ok(Position {
        x: axis("x")?,
        y: axis("y")?,
        z: axis("z")?,
    })
}

/// The executor command for a container call, with its input validated.
/// `at` is `None` only for the resource-level `inventory.drops`.
pub(crate) fn command(
    method: &str,
    at: Option<At>,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    let operation = move || operation.ok_or_else(|| invalid("operationId is required"));
    let at = move || at.ok_or_else(|| invalid("this method needs sessionId and generation"));
    Ok(Command::Containers(Box::new(match method {
        "inventory.list" => {
            fields(input, &["cursor", "container"], &[])?;
            let container = match input.get("container") {
                None => ContainerRef::Bag,
                some => container(some)?,
            };
            ContainerCommand::List {
                at: at()?,
                container,
                cursor: cursor(input)?,
            }
        }
        "inventory.transfer" => {
            const ALL: [&str; 8] = [
                "from",
                "fromSlot",
                "to",
                "toSlot",
                "itemId",
                "quantity",
                "fromVersion",
                "toVersion",
            ];
            fields(input, &[&ALL[..], &["instanceId"]].concat(), &ALL)?;
            let transfer = TransferStack::new(
                container(input.get("from"))?,
                slot(input, "fromSlot")?,
                container(input.get("to"))?,
                slot(input, "toSlot")?,
                item(input)?,
                quantity(input)?,
                seen(input, "fromVersion")?,
                seen(input, "toVersion")?,
            )
            .map_err(|e| match e {
                fsx_domain::containers::InputError::BagToBag => {
                    invalid("a move inside the bag is inventory.move")
                }
                fsx_domain::containers::InputError::SameSlot => {
                    invalid("fromSlot and toSlot must differ inside one container")
                }
                _ => invalid(
                    "one side must be the actor's bag, unless both are the same stash, drop or vehicle part",
                ),
            })?
            .with_instance(crate::items::instance(input)?);
            ContainerCommand::Transfer {
                at: at()?,
                resource,
                operation: operation()?,
                input: transfer,
            }
        }
        "inventory.drop" => {
            const ALL: [&str; 6] = [
                "fromSlot",
                "itemId",
                "quantity",
                "expectedVersion",
                "position",
                "bucket",
            ];
            fields(input, &[&ALL[..], &["instanceId"]].concat(), &ALL)?;
            let bucket = int(input, "bucket")
                .and_then(|n| Bucket::new(n).ok())
                .ok_or_else(|| invalid("bucket must be an integer from 0 to 2147483647"))?;
            ContainerCommand::Drop {
                input: DropStack {
                    from_slot: slot(input, "fromSlot")?,
                    item: item(input)?,
                    quantity: quantity(input)?,
                    expected: version(input, "expectedVersion")?,
                    position: position(input.get("position"))?,
                    bucket,
                    instance: crate::items::instance(input)?,
                },
                at: at()?,
                resource,
                operation: operation()?,
            }
        }
        "inventory.give" => {
            const ALL: [&str; 5] = [
                "toCharacterId",
                "fromSlot",
                "itemId",
                "quantity",
                "expectedVersion",
            ];
            fields(input, &[&ALL[..], &["instanceId"]].concat(), &ALL)?;
            let to = match input.get("toCharacterId") {
                Some(Value::Str(s)) => {
                    CharacterId::parse(s).map_err(|_| invalid("toCharacterId is not valid"))?
                }
                _ => return Err(invalid("toCharacterId must be a string")),
            };
            ContainerCommand::Give {
                input: GiveStack {
                    to,
                    from_slot: slot(input, "fromSlot")?,
                    item: item(input)?,
                    quantity: quantity(input)?,
                    expected: version(input, "expectedVersion")?,
                    instance: crate::items::instance(input)?,
                },
                at: at()?,
                resource,
                operation: operation()?,
            }
        }
        "inventory.drops" => {
            fields(input, &["cursor"], &[])?;
            ContainerCommand::Drops {
                cursor: cursor(input)?,
            }
        }
        _ => return Err(Refusal::new(ErrorCode::Unsupported, "unknown method")),
    })))
}

/// The stash filter (`stashes`): a stash must be configured (otherwise the
/// call is `INVALID_ARGUMENT`) and in the resource's list (otherwise
/// `FORBIDDEN`), before any work is queued.
pub(crate) fn allowed(
    command: &Command,
    resource: Option<&Resource>,
    cfg: &Config,
) -> Result<(), Refusal> {
    let Command::Containers(c) = command else {
        return Ok(());
    };
    for stash in c.stashes() {
        let configured = cfg
            .inventory
            .as_ref()
            .is_some_and(|i| i.stashes.contains_key(stash.as_str()));
        // Any other stash may be a runtime one: `stashes_ext::guard`
        // sends it on guarded.
        if !configured {
            continue;
        }
        if !resource.is_some_and(|r| r.stashes.contains(stash.as_str())) {
            return Err(Refusal::new(
                ErrorCode::Forbidden,
                "the resource may not open this stash",
            ));
        }
    }
    Ok(())
}

/// The wire `value` of one container page.
pub(crate) fn page_value(page: &ContainerPage, next: Option<String>) -> serde_json::Value {
    let mut v = json!({
        "kind": page.kind,
        "version": page.version.to_string(),
        "slotLimit": page.slot_limit,
        "massLimitG": page.mass_limit_g,
        "closed": page.closed,
        "items": page.stacks.iter().map(crate::inventory::stack_value).collect::<Vec<_>>(),
    });
    if let Some(label) = &page.label {
        v["label"] = label.as_str().into();
    }
    if let Some(next) = next {
        v["nextCursor"] = next.into();
    }
    v
}

/// The wire `value` of one page of open drops.
pub(crate) fn drops_value(items: &[DropView], next: Option<String>) -> serde_json::Value {
    let mut v = json!({"items": items.iter().map(DropView::to_json).collect::<Vec<_>>()});
    if let Some(next) = next {
        v["nextCursor"] = next.into();
    }
    v
}

/// One catalog entry: an item or a stash definition.
pub enum Entry<'a> {
    Item {
        id: &'a str,
        label: &'a str,
        mass_g: u32,
        stack_limit: u32,
        /// `[items.<id>.use]`: published so a resource knows what is usable.
        use_: Option<&'a crate::inventory::UseConfig>,
        /// Each unit is an instance.
        unique: bool,
        /// `[items.<id>.weapon]`.
        weapon: Option<&'a crate::items::WeaponConfig>,
    },
    Stash {
        id: &'a str,
        stash: &'a StashConfig,
    },
}

fn cm(c: i32) -> String {
    Centimetres::new(i64::from(c)).map_or_else(|_| "0".into(), |c| c.to_string())
}

/// An item's status effects. A number on the link is an integer from 0 up,
/// and one below that closes the link, so an effect that lowers a status
/// goes as a signed decimal string; the adapter reads both as numbers.
fn effects_json(effects: &BTreeMap<String, i64>) -> serde_json::Value {
    let wire = |points: &i64| match points {
        0.. => json!(points),
        _ => json!(points.to_string()),
    };
    let map: serde_json::Map<_, _> = effects
        .iter()
        .map(|(id, p)| (id.clone(), wire(p)))
        .collect();
    map.into()
}

fn entry_json(e: &Entry<'_>) -> serde_json::Value {
    match e {
        Entry::Item {
            id,
            label,
            mass_g,
            stack_limit,
            use_,
            unique,
            weapon,
        } => {
            let mut v =
                json!({"id": id, "label": label, "massG": mass_g, "stackLimit": stack_limit});
            if let Some(u) = use_ {
                v["use"] = json!({"consume": u.consume, "status": effects_json(&u.status)});
                if let Some(h) = &u.handler {
                    v["use"]["handler"] = h.as_str().into();
                }
            }
            if *unique {
                v["unique"] = true.into();
            }
            if let Some(w) = weapon {
                v["weapon"] = json!({"hash": w.hash, "throwable": w.throwable});
                if let Some(a) = &w.ammo_item {
                    v["weapon"]["ammoItem"] = a.as_str().into();
                }
            }
            v
        }
        Entry::Stash { id, stash: s } => {
            let mut v = json!({
                "id": id, "label": s.label, "slotLimit": s.slot_limit,
                "massLimitG": s.mass_limit_g, "owner": s.owner,
                "radius": cm(i32::try_from(s.radius_cm).unwrap_or(0)),
            });
            if let Some(g) = &s.group {
                v["group"] = g.as_str().into();
                v["minGrade"] = s.min_grade.unwrap_or(0).into();
                v["onDuty"] = s.on_duty.into();
            }
            if let Some([x, y, z]) = s.position {
                v["position"] = json!({"x": cm(x), "y": cm(y), "z": cm(z)});
            }
            v
        }
    }
}

/// One catalog page from its entries, the drop settings and the digest.
pub fn catalog_value(
    digest: &str,
    drops: Option<&DropsConfig>,
    entries: &[Entry<'_>],
    next: Option<String>,
) -> serde_json::Value {
    let items: Vec<serde_json::Value> = entries
        .iter()
        .filter(|e| matches!(e, Entry::Item { .. }))
        .map(entry_json)
        .collect();
    let stashes: Vec<serde_json::Value> = entries
        .iter()
        .filter(|e| matches!(e, Entry::Stash { .. }))
        .map(entry_json)
        .collect();
    let drops = drops.map_or(serde_json::Value::Null, |d| {
        json!({"slotLimit": d.slot_limit, "massLimitG": d.mass_limit_g,
               "lifetimeMinutes": d.lifetime_minutes, "clearOnRestart": d.clear_on_restart})
    });
    let mut v = json!({"configDigest": digest, "drops": drops, "items": items, "stashes": stashes});
    if let Some(next) = next {
        v["nextCursor"] = next.into();
    }
    v
}

/// `inventory.catalog`: item definitions, then stash definitions, in ID order
/// and pages of [`CATALOG_PAGE`], each with the drop settings and the
/// `configDigest` they came from. The configuration is fixed for the life of
/// the process; a cursor binds its digest.
pub(crate) fn catalog(cfg: &Config, input: &Object) -> Result<serde_json::Value, Refusal> {
    fields(input, &["cursor"], &[])?;
    let digest = cfg.digest();
    let binding = &digest[..16];
    let start = match cursor(input)? {
        None => 0,
        Some(c) => c
            .strip_prefix("c1-")
            .and_then(|rest| rest.split_once('-'))
            .filter(|(_, bound)| *bound == binding)
            .and_then(|(n, _)| fsx_types::num::parse_decimal("cursor", n, 1 << 20).ok())
            .and_then(|n| usize::try_from(n).ok())
            .ok_or(Refusal::new(
                ErrorCode::StaleCursor,
                "the cursor is not current; start a fresh listing",
            ))?,
    };
    let Some(inv) = &cfg.inventory else {
        return Err(Refusal::new(
            ErrorCode::Unsupported,
            "inventory is not enabled",
        ));
    };
    let mut entries: Vec<Entry<'_>> = inv
        .items
        .iter()
        .map(|(id, i)| Entry::Item {
            id,
            label: &i.label,
            mass_g: i.mass_g,
            stack_limit: i.stack_limit,
            use_: i.use_.as_ref(),
            unique: i.unique,
            weapon: i.weapon.as_ref(),
        })
        .collect();
    entries.extend(
        inv.stashes
            .iter()
            .map(|(id, stash)| Entry::Stash { id, stash }),
    );
    let total = entries.len();
    let end = start.saturating_add(CATALOG_PAGE).min(total);
    let page: Vec<Entry<'_>> = entries
        .into_iter()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect();
    let next = (end < total).then(|| format!("c1-{end}-{binding}"));
    Ok(catalog_value(&digest, inv.drops.as_ref(), &page, next))
}
