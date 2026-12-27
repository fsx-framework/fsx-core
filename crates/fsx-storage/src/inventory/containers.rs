// SPDX-License-Identifier: GPL-3.0-only
//! Container rows for stashes and drops: resolving a wire reference for an
//! actor, stash policy, container pages, the open-drop listing and the rows
//! the durable commands share. Every reference resolves relative to the
//! actor: its own bag, a shared stash or its own per-character stash, or a
//! drop. No reference reaches another character's bag or per-character stash.

use super::{corrupt, load_bag, load_contents, stack_views, version_of};
use crate::cached::Cached;
use crate::identity::{expect_one, integrity};
use crate::tx::Transaction;
use fsx_core::containers::{ContainerEvent, ContainerKey, ContainerPage, DropView};
use fsx_core::outcome::{Fault, Refusal};
use fsx_domain::containers::{
    Bucket, Centimetres, ContainerRef, DropId, DropSettings, Position, SeenVersion, Side, StashId,
    StashOwner,
};
use fsx_domain::groups::{Grade, GroupId};
use fsx_domain::inventory::{ContainerLimits, ContainerVersion, Contents};
use fsx_domain::shop::Requirement;
use fsx_domain::vehicles::{Vehicle, VehicleId, VehiclePart, VehicleSettings};
use fsx_types::{CharacterId, ErrorCode, ResourceName};
use rusqlite::{Connection, OptionalExtension, params};

/// A stored stash definition.
#[derive(Clone, Debug)]
pub(crate) struct StashRow {
    pub(crate) id: StashId,
    pub(crate) label: String,
    pub(crate) owner: StashOwner,
    pub(crate) limits: ContainerLimits,
    pub(crate) requirement: Option<Requirement>,
    /// A runtime stash owned by one character.
    pub(crate) owner_character: Option<CharacterId>,
    /// The resource that defined a runtime stash.
    pub(crate) definer: Option<ResourceName>,
}

/// A container read inside a transaction.
pub(crate) struct Held {
    pub(crate) id: i64,
    pub(crate) version: ContainerVersion,
    pub(crate) contents: Contents,
    pub(crate) closed: bool,
    /// A drop's expiry, `None` for never or for other kinds.
    pub(crate) expires_at: Option<i64>,
}

/// What a wire reference names for one actor.
pub(crate) enum Resolved {
    Bag(Held),
    Stash {
        def: Box<StashRow>,
        /// `None`: the actor's per-character stash does not exist yet.
        held: Option<Held>,
        /// The empty contents of a stash not created yet.
        empty: Contents,
        key: ContainerKey,
    },
    Drop {
        id: DropId,
        held: Held,
    },
    /// A vehicle's trunk or glovebox, created by its first item like a
    /// per-character stash.
    Vehicle {
        vehicle: Box<Vehicle>,
        part: VehiclePart,
        held: Option<Held>,
        empty: Contents,
    },
}

impl Resolved {
    pub(crate) fn held(&self) -> Option<&Held> {
        match self {
            Resolved::Bag(h) | Resolved::Drop { held: h, .. } => Some(h),
            Resolved::Stash { held, .. } | Resolved::Vehicle { held, .. } => held.as_ref(),
        }
    }

    /// The container's contents, empty for a stash not created yet.
    pub(crate) fn contents(&self) -> &Contents {
        match self {
            Resolved::Bag(h) | Resolved::Drop { held: h, .. } => &h.contents,
            Resolved::Stash { held: Some(h), .. } => &h.contents,
            Resolved::Stash {
                held: None, empty, ..
            } => empty,
            Resolved::Vehicle { held: Some(h), .. } => &h.contents,
            Resolved::Vehicle {
                held: None, empty, ..
            } => empty,
        }
    }

    pub(crate) fn version(&self) -> SeenVersion {
        self.held()
            .map_or(SeenVersion::ABSENT, |h| SeenVersion::from(h.version))
    }

    /// Closed, or a drop past its expiry that the timer has not closed yet.
    pub(crate) fn closed(&self, now: i64) -> bool {
        match self {
            Resolved::Drop { held, .. } => held.closed || held.expires_at.is_some_and(|e| e <= now),
            _ => false,
        }
    }

    /// This side of a transfer plan.
    pub(crate) fn side(&self, now: i64) -> Side<'_> {
        Side {
            contents: self.contents(),
            version: self.version(),
            closed: self.closed(now),
        }
    }

    /// The `inventory.container` key, for stashes and drops.
    pub(crate) fn key(&self) -> Option<ContainerKey> {
        match self {
            Resolved::Bag(_) => None,
            Resolved::Stash { key, .. } => Some(key.clone()),
            Resolved::Drop { id, .. } => Some(ContainerKey::Drop(id.clone())),
            Resolved::Vehicle { vehicle, part, .. } => {
                Some(ContainerKey::Vehicle(vehicle.id.clone(), *part))
            }
        }
    }

    /// Whether the actor may open this side: a stash's policy, a vehicle's
    /// owner or key holders; bags and drops always.
    pub(crate) fn admits(
        &self,
        conn: &Connection,
        character: &CharacterId,
        duty: Option<&GroupId>,
    ) -> Result<bool, Fault> {
        match self {
            Resolved::Stash { def, .. } => admits(conn, def, character, duty),
            Resolved::Vehicle { vehicle, .. } => {
                let grade = match vehicle.owner.group() {
                    Some(g) => crate::groups::grade_of(conn, character.as_str(), g)?,
                    None => None,
                };
                Ok(vehicle.admits(character, grade))
            }
            _ => Ok(true),
        }
    }
}

pub(crate) fn unknown_stash() -> Refusal {
    Refusal::new(ErrorCode::InvalidArgument, "unknown stash")
}

pub(crate) fn unknown_drop() -> Refusal {
    Refusal::new(ErrorCode::InvalidArgument, "unknown drop")
}

pub(crate) fn unknown_vehicle() -> Refusal {
    Refusal::new(ErrorCode::InvalidArgument, "unknown vehicle")
}

fn no_vehicles() -> Refusal {
    Refusal::new(ErrorCode::Unsupported, "vehicles are not enabled")
}

fn grade(n: i64) -> Option<Grade> {
    u32::try_from(n).ok().and_then(|n| Grade::new(n).ok())
}

/// The configured stash `id`, if it is defined and not removed.
pub(crate) fn stash_row(conn: &Connection, id: &StashId) -> Result<Option<StashRow>, Fault> {
    type Raw = (
        String,
        String,
        i64,
        i64,
        Option<String>,
        Option<i64>,
        i64,
        Option<String>,
        Option<String>,
    );
    let row: Option<Raw> = conn
        .query_row_cached(
            "SELECT label, owner, slot_limit, mass_limit_g, group_id, min_grade, on_duty, \
             owner_character, resource FROM stashes WHERE stash_id = ?1 AND removed_at IS NULL",
            [id.as_str()],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            },
        )
        .optional()
        .map_err(integrity)?;
    let Some((label, owner, slots, mass, group, min, duty, owner_character, definer)) = row else {
        return Ok(None);
    };
    let owner_character = owner_character
        .map(|c| CharacterId::parse(&c).map_err(|_| corrupt("stash owner character")))
        .transpose()?;
    let definer = definer
        .map(|r| ResourceName::parse(&r).map_err(|_| corrupt("stash resource")))
        .transpose()?;
    let limits = u32::try_from(slots)
        .ok()
        .zip(u32::try_from(mass).ok())
        .and_then(|(s, m)| ContainerLimits::new(s, m).ok())
        .ok_or_else(|| corrupt("stash limit"))?;
    let requirement = match (group, min) {
        (None, None) if duty == 0 => None,
        (Some(g), Some(n)) => Some(Requirement {
            group: GroupId::parse(&g).map_err(|_| corrupt("stash group"))?,
            min_grade: grade(n).ok_or_else(|| corrupt("stash grade"))?,
            on_duty: duty == 1,
        }),
        _ => return Err(corrupt("stash policy")),
    };
    Ok(Some(StashRow {
        id: id.clone(),
        label,
        owner: StashOwner::parse(&owner).ok_or_else(|| corrupt("stash owner"))?,
        limits,
        requirement,
        owner_character,
        definer,
    }))
}

/// Whether `character`, on duty for `duty`, meets the stash's policy.
pub(crate) fn admits(
    conn: &Connection,
    def: &StashRow,
    character: &CharacterId,
    duty: Option<&GroupId>,
) -> Result<bool, Fault> {
    if let Some(owner) = &def.owner_character {
        return Ok(owner == character);
    }
    let Some(r) = &def.requirement else {
        return Ok(true);
    };
    let g = crate::groups::grade_of(conn, character.as_str(), &r.group)?;
    Ok(r.admits(g, duty))
}

/// One container row by its selector, with its contents.
fn held_where(
    conn: &Connection,
    filter: &str,
    args: &[&dyn rusqlite::ToSql],
) -> Result<Option<Held>, Fault> {
    type Raw = (i64, i64, u32, u32, Option<i64>, Option<i64>);
    let row: Option<Raw> = conn
        .query_row_cached(
            &format!(
                "SELECT container_id, version, slot_limit, mass_limit_g, closed_at, expires_at \
                 FROM containers WHERE {filter}"
            ),
            args,
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()
        .map_err(integrity)?;
    let Some((id, version, slots, mass, closed, expires)) = row else {
        return Ok(None);
    };
    let limits = ContainerLimits::new(slots, mass).map_err(|_| corrupt("container limit"))?;
    Ok(Some(Held {
        id,
        version: version_of(version)?,
        contents: load_contents(conn, id, limits)?,
        closed: closed.is_some(),
        expires_at: expires,
    }))
}

/// A drop's container by its ID.
pub(crate) fn drop_held(conn: &Connection, id: &DropId) -> Result<Option<Held>, Fault> {
    held_where(conn, "kind = 'drop' AND drop_id = ?1", &[&id.as_str()])
}

/// Resolve `r` for `character`. An unknown stash, drop or vehicle is
/// `INVALID_ARGUMENT`; a missing bag or shared stash container is an
/// integrity fault. `vehicles` is `[vehicles]` when the module is on.
pub(crate) fn resolve(
    conn: &Connection,
    character: &CharacterId,
    r: &ContainerRef,
    vehicles: Option<&VehicleSettings>,
) -> Result<Result<Resolved, Refusal>, Fault> {
    Ok(Ok(match r {
        ContainerRef::Bag => {
            let bag = load_bag(conn, character)?
                .ok_or_else(|| Fault::Integrity("a ready character has no bag".into()))?;
            Resolved::Bag(Held {
                id: bag.id,
                version: bag.version,
                contents: bag.contents,
                closed: false,
                expires_at: None,
            })
        }
        ContainerRef::Stash(id) => {
            let Some(def) = stash_row(conn, id)? else {
                return Ok(Err(unknown_stash()));
            };
            match def.owner {
                StashOwner::Shared => shared_stash(conn, def)?,
                StashOwner::Character => {
                    let held = held_where(
                        conn,
                        "kind = 'stash' AND stash_id = ?1 AND character_id = ?2",
                        &[&id.as_str(), &character.as_str()],
                    )?;
                    stash(def, held, Some(character.clone()))?
                }
            }
        }
        ContainerRef::Drop(id) => match drop_held(conn, id)? {
            Some(held) => Resolved::Drop {
                id: id.clone(),
                held,
            },
            None => return Ok(Err(unknown_drop())),
        },
        ContainerRef::Vehicle(id, part) => return vehicle_part(conn, id, *part, vehicles),
    }))
}

/// A stash side: its key names `character` for a per-character stash.
fn stash(
    def: StashRow,
    held: Option<Held>,
    character: Option<CharacterId>,
) -> Result<Resolved, Fault> {
    let empty = Contents::new(def.limits, Vec::new())
        .map_err(|c| Fault::Integrity(format!("empty stash: {}", c.0)))?;
    let key = ContainerKey::Stash {
        id: def.id.clone(),
        character,
        definer: def.definer.clone(),
    };
    Ok(Resolved::Stash {
        def: Box::new(def),
        held,
        empty,
        key,
    })
}

/// A shared stash with its one container; every runtime stash is one.
pub(crate) fn shared_stash(conn: &Connection, def: StashRow) -> Result<Resolved, Fault> {
    let held = held_where(
        conn,
        "kind = 'stash' AND stash_id = ?1 AND character_id IS NULL",
        &[&def.id.as_str()],
    )?
    .ok_or_else(|| Fault::Integrity("a shared stash has no container".into()))?;
    stash(def, Some(held), None)
}

/// A registered vehicle's trunk or glovebox; `INVALID_ARGUMENT` for an
/// unknown vehicle.
pub(crate) fn vehicle_part(
    conn: &Connection,
    id: &VehicleId,
    part: VehiclePart,
    vehicles: Option<&VehicleSettings>,
) -> Result<Result<Resolved, Refusal>, Fault> {
    let Some(settings) = vehicles else {
        return Ok(Err(no_vehicles()));
    };
    let Some(vehicle) = crate::vehicles::load(conn, id)? else {
        return Ok(Err(unknown_vehicle()));
    };
    let held = held_where(
        conn,
        "kind = 'vehicle' AND vehicle_id = ?1 AND part = ?2",
        &[&id.as_str(), &part.as_str()],
    )?;
    let limits = settings
        .class(&vehicle.class)
        .map(|c| c.limits(part))
        .ok_or_else(|| Fault::Integrity("no default vehicle storage class".into()))?;
    let empty = Contents::new(limits, Vec::new())
        .map_err(|c| Fault::Integrity(format!("empty vehicle part: {}", c.0)))?;
    Ok(Ok(Resolved::Vehicle {
        vehicle: Box::new(vehicle),
        part,
        held,
        empty,
    }))
}

/// Create a vehicle part's container inside the transaction that first
/// puts an item into it: opening version 0, which this transaction
/// advances to 1, with the limits of the vehicle's storage class now.
pub(crate) fn open_vehicle_part(
    tx: &Transaction<'_>,
    vehicle: &Vehicle,
    part: VehiclePart,
    limits: ContainerLimits,
    now: i64,
) -> Result<i64, Fault> {
    expect_one(tx.execute_cached(
        "INSERT INTO containers (kind, vehicle_id, part, slot_limit, mass_limit_g, \
         opening_version, version, created_at) VALUES ('vehicle', ?1, ?2, ?3, ?4, 0, 1, ?5)",
        params![
            vehicle.id.as_str(),
            part.as_str(),
            limits.slot_limit(),
            limits.mass_limit_g(),
            now
        ],
    ))?;
    Ok(tx.last_insert_rowid())
}

/// Create `character`'s container of a per-character stash inside the
/// transaction that first puts an item into it: opening version 0, which
/// this transaction advances to 1.
pub(crate) fn open_character_stash(
    tx: &Transaction<'_>,
    def: &StashRow,
    character: &CharacterId,
    now: i64,
) -> Result<i64, Fault> {
    expect_one(tx.execute_cached(
        "INSERT INTO containers (kind, character_id, stash_id, slot_limit, mass_limit_g, \
         opening_version, version, created_at) VALUES ('stash', ?1, ?2, ?3, ?4, 0, 1, ?5)",
        params![
            character.as_str(),
            def.id.as_str(),
            def.limits.slot_limit(),
            def.limits.mass_limit_g(),
            now
        ],
    ))?;
    Ok(tx.last_insert_rowid())
}

/// Record a drop's change: its last change time and the expiry derived from
/// it (`settings`; without them the stored expiry stands).
pub(crate) fn touch_drop(
    tx: &Transaction<'_>,
    container: i64,
    settings: Option<&DropSettings>,
    now: i64,
) -> Result<(), Fault> {
    match settings {
        Some(s) => expect_one(tx.execute_cached(
            "UPDATE containers SET changed_at = ?1, expires_at = ?2 \
             WHERE container_id = ?3 AND kind = 'drop' AND closed_at IS NULL",
            params![now, s.expires_at(now), container],
        )),
        None => expect_one(tx.execute_cached(
            "UPDATE containers SET changed_at = ?1, expires_at = max(expires_at, ?1) \
             WHERE container_id = ?2 AND kind = 'drop' AND closed_at IS NULL",
            params![now, container],
        )),
    }
}

/// Close an emptied drop for good and audit the closing.
pub(crate) fn close_drop_row(
    tx: &Transaction<'_>,
    container: i64,
    drop: &DropId,
    reason: &str,
    sequence: Option<i64>,
    now: i64,
) -> Result<(), Fault> {
    expect_one(tx.execute_cached(
        "UPDATE containers SET closed_at = ?1, closed_reason = ?2 \
         WHERE container_id = ?3 AND kind = 'drop' AND closed_at IS NULL",
        params![now, reason, container],
    ))?;
    let subject =
        serde_json::json!({"dropId": drop.as_str(), "reason": reason, "sequence": sequence})
            .to_string();
    expect_one(tx.execute_cached(
        "INSERT INTO audit_events (sequence, action, subject, at) \
         VALUES (NULL, 'inventory.drop.closed', ?1, ?2)",
        params![subject, now],
    ))
}

/// The ref and version of one side, for a durable result.
pub(crate) fn side_json(
    r: &ContainerRef,
    version: ContainerVersion,
    closed: bool,
    slots: serde_json::Value,
) -> serde_json::Value {
    let mut v = serde_json::json!({
        "kind": r.kind(),
        "version": version.to_string(),
        "slots": slots,
    });
    if let Some(id) = r.id() {
        v["id"] = id.into();
    }
    if let Some(part) = r.part() {
        v["part"] = part.as_str().into();
    }
    if closed {
        v["closed"] = true.into();
    }
    v
}

/// The event for a changed stash or drop.
pub(crate) fn event(key: ContainerKey, version: ContainerVersion, closed: bool) -> ContainerEvent {
    ContainerEvent {
        key,
        version,
        closed,
        opened: None,
    }
}

/// `inventory.list` storage read for any container.
#[allow(clippy::too_many_arguments)]
pub(crate) fn page(
    conn: &Connection,
    character: &CharacterId,
    r: &ContainerRef,
    duty: Option<&GroupId>,
    vehicles: Option<&VehicleSettings>,
    after: u32,
    limit: u32,
    now: i64,
) -> Result<Result<ContainerPage, Refusal>, Fault> {
    let resolved = match resolve(conn, character, r, vehicles)? {
        Ok(x) => x,
        Err(refusal) => return Ok(Err(refusal)),
    };
    if !resolved.admits(conn, character, duty)? {
        return Ok(Err(Refusal::new(
            ErrorCode::PolicyDenied,
            match resolved {
                Resolved::Vehicle { .. } => "the actor is neither the owner nor a key holder",
                _ => "the actor is outside this stash's policy",
            },
        )));
    }
    page_of(conn, &resolved, after, limit, now).map(Ok)
}

/// One page of an opened container.
pub(crate) fn page_of(
    conn: &Connection,
    resolved: &Resolved,
    after: u32,
    limit: u32,
    now: i64,
) -> Result<ContainerPage, Fault> {
    let closed = resolved.closed(now);
    let limits = resolved.contents().limits();
    let (kind, label) = match resolved {
        Resolved::Bag(_) => ("bag", None),
        Resolved::Stash { def, .. } => ("stash", Some(def.label.clone())),
        Resolved::Drop { .. } => ("drop", None),
        Resolved::Vehicle { .. } => ("vehicle", None),
    };
    let stacks = match resolved.held().filter(|_| !closed) {
        Some(h) => stack_views(conn, h.id, after, limit)?,
        None => Vec::new(),
    };
    Ok(ContainerPage {
        kind,
        label,
        slot_limit: limits.slot_limit(),
        mass_limit_g: limits.mass_limit_g(),
        closed,
        version: resolved.version(),
        stacks,
    })
}

fn position(x: i64, y: i64, z: i64) -> Result<Position, Fault> {
    let c = |v: i64| Centimetres::new(v).map_err(|_| corrupt("drop position"));
    Ok(Position {
        x: c(x)?,
        y: c(y)?,
        z: c(z)?,
    })
}

/// `inventory.drops`: open, unexpired drops above `after` in ID order.
pub(crate) fn drops(
    conn: &Connection,
    after: Option<&DropId>,
    limit: u32,
    now: i64,
) -> Result<Vec<DropView>, Fault> {
    type Raw = (String, i64, i64, i64, i64, i64, Option<i64>, u32, i64);
    let mut stmt = conn
        .prepare_cached(
            "SELECT c.drop_id, c.pos_x, c.pos_y, c.pos_z, c.bucket, c.version, c.expires_at, \
             (SELECT count(*) FROM item_stacks s WHERE s.container_id = c.container_id), \
             (SELECT coalesce(sum(s.quantity * d.mass_g), 0) FROM item_stacks s \
              JOIN item_definitions d ON d.item_id = s.item_id WHERE s.container_id = c.container_id) \
             FROM containers c WHERE c.kind = 'drop' AND c.closed_at IS NULL \
             AND (c.expires_at IS NULL OR c.expires_at > ?1) AND c.drop_id > ?2 \
             ORDER BY c.drop_id LIMIT ?3",
        )
        .map_err(integrity)?;
    let rows: Vec<Raw> = stmt
        .query_map(params![now, after.map_or("", DropId::as_str), limit], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
            ))
        })
        .map_err(integrity)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(integrity)?;
    rows.into_iter()
        .map(|(id, x, y, z, bucket, version, expires, used, mass)| {
            Ok(DropView {
                id: DropId::parse(&id).map_err(|_| corrupt("drop ID"))?,
                position: position(x, y, z)?,
                bucket: u32::try_from(bucket)
                    .ok()
                    .and_then(|b| Bucket::new(b).ok())
                    .ok_or_else(|| corrupt("drop bucket"))?,
                version: version_of(version)?,
                used_slots: used,
                mass_g: u64::try_from(mass).map_err(|_| corrupt("drop mass"))?,
                expires_at: expires,
            })
        })
        .collect()
}

/// Advance a container's version once (guarded), or keep a container just
/// created at version 1 by this transaction.
pub(crate) fn step(
    tx: &Transaction<'_>,
    held: Option<&Held>,
    created: Option<i64>,
) -> Result<ContainerVersion, Fault> {
    match (held, created) {
        (Some(h), _) => super::advance(tx, h.id, h.version),
        (None, Some(_)) => Ok(ContainerVersion::FIRST),
        (None, None) => Err(Fault::Integrity("a changed container has no row".into())),
    }
}
