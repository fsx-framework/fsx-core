// SPDX-License-Identifier: GPL-3.0-only
//! Owned vehicles in SQLite.
//!
//! `vehicle.register` and the four changes follow the receipt algorithm of
//! `identity.rs`. A registration derives the vehicle's ID, plate and VIN
//! from the operation's scoped key, so a retry before commit derives the
//! same ones and a retry after commit answers the stored receipt. The plate
//! is the pattern's entry at a derived index, probing forward past plates
//! already taken; a pattern with no free plate in reach declines
//! `LIMIT_EXCEEDED`. Plate and VIN are unique by index, so a race can never
//! register one twice.
//!
//! A commit updates the vehicle row with a guarded version step, rewrites
//! the key holders when they change (a transfer clears them), journals one
//! `vehicle_changes` row and records the receipt, and returns the
//! `vehicle.changed` event. Registration also records its budget spend.
//! The operator's `vehicles give` registers offline under the reserved
//! operator resource.

use crate::StorageError;
use crate::cached::Cached;
use crate::identity::{Entry, Key, SqliteStorage, commit, expect_one, integrity, record_key_by};
use crate::inventory::grants::{Begun, active, begin, spend, spent};
use crate::inventory::issue::OPERATOR;
use crate::tx::Transaction;
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::{Actor, Scope, VehicleChange};
use fsx_core::vehicles::{VehicleEvent, VehicleLookup};
use fsx_domain::groups::{Grade, GroupId};
use fsx_domain::vehicles::{
    KEYS_VERSION, Keys, Model, PROPS_VERSION, Plate, Props, REGISTER_VERSION, RegisterVehicle,
    STORE_VERSION, Stored, TRANSFER_VERSION, VIN_LEN, Vehicle, VehicleClass, VehicleId,
    VehicleOwner, VehicleSettings, VehicleVersion, Vin, default_class,
};
use fsx_domain::vehicles_ext::{DEREGISTER_VERSION, PLATE_VERSION};
use fsx_types::{CharacterId, EraId, ErrorCode, OperationId, OperatorName, ReceiptReason};
use rusqlite::{Connection, OptionalExtension, params};

/// Plates probed past the derived index before a registration declines.
pub const PLATE_PROBES: u64 = 4096;

fn corrupt(what: &str) -> Fault {
    Fault::Integrity(format!("stored vehicle has an invalid {what}"))
}

fn disabled() -> Refusal {
    Refusal::new(ErrorCode::Unsupported, "vehicles are not enabled")
}

fn unknown() -> Refusal {
    Refusal::new(ErrorCode::InvalidArgument, "unknown vehicle")
}

/// SHA-256 over length-prefixed parts.
fn digest(parts: &[&str]) -> [u8; 32] {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for part in parts {
        ctx.update(&(part.len() as u64).to_be_bytes());
        ctx.update(part.as_bytes());
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(ctx.finish().as_ref());
    out
}

/// One stored vehicle row, as read.
pub(crate) struct Row {
    id: String,
    model: String,
    plate: String,
    vin: String,
    owner_kind: String,
    owner_id: String,
    min_grade: Option<i64>,
    class: String,
    stored: String,
    props: String,
    version: i64,
}

/// Registered vehicles only: a deregistered one is out of every read.
pub(crate) const COLUMNS: &str = "vehicle_id, model, plate, vin, owner_kind, owner_id, min_grade, \
     class, stored, props, version FROM vehicles v WHERE deregistered_at IS NULL";

pub(crate) fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        id: r.get(0)?,
        model: r.get(1)?,
        plate: r.get(2)?,
        vin: r.get(3)?,
        owner_kind: r.get(4)?,
        owner_id: r.get(5)?,
        min_grade: r.get(6)?,
        class: r.get(7)?,
        stored: r.get(8)?,
        props: r.get(9)?,
        version: r.get(10)?,
    })
}

/// A stored owner.
fn owner_of(kind: &str, id: &str, min_grade: Option<i64>) -> Result<VehicleOwner, Fault> {
    match (kind, min_grade) {
        ("character", None) => CharacterId::parse(id)
            .map(VehicleOwner::Character)
            .map_err(|_| corrupt("owner")),
        ("group", Some(n)) => Ok(VehicleOwner::Group {
            group: GroupId::parse(id).map_err(|_| corrupt("owner group"))?,
            min_grade: u32::try_from(n)
                .ok()
                .and_then(|n| Grade::new(n).ok())
                .ok_or_else(|| corrupt("owner grade"))?,
        }),
        _ => Err(corrupt("owner")),
    }
}

fn min_grade(owner: &VehicleOwner) -> Option<i64> {
    owner.min_grade().map(|g| i64::from(g.get()))
}

/// The key holders of a vehicle, sorted.
fn keys(conn: &Connection, id: &str) -> Result<Keys, Fault> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT character_id FROM vehicle_keys WHERE vehicle_id = ?1 ORDER BY character_id",
        )
        .map_err(integrity)?;
    let ids = stmt
        .query_map([id], |r| r.get::<_, String>(0))
        .map_err(integrity)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(integrity)?;
    let ids = ids
        .iter()
        .map(|c| CharacterId::parse(c).map_err(|_| corrupt("key holder")))
        .collect::<Result<Vec<_>, _>>()?;
    Keys::new(ids).map_err(|_| corrupt("key list"))
}

pub(crate) fn vehicle(conn: &Connection, r: Row) -> Result<Vehicle, Fault> {
    Ok(Vehicle {
        keys: keys(conn, &r.id)?,
        id: VehicleId::parse(&r.id).map_err(|_| corrupt("ID"))?,
        model: Model::parse(&r.model).map_err(|_| corrupt("model"))?,
        plate: Plate::parse(&r.plate).map_err(|_| corrupt("plate"))?,
        vin: Vin::parse(&r.vin).map_err(|_| corrupt("VIN"))?,
        owner: owner_of(&r.owner_kind, &r.owner_id, r.min_grade)?,
        class: VehicleClass::parse(&r.class).map_err(|_| corrupt("class"))?,
        stored: Stored::parse(&r.stored).map_err(|_| corrupt("storage"))?,
        props: Props::parse(&r.props).map_err(|_| corrupt("props"))?,
        version: u64::try_from(r.version)
            .ok()
            .and_then(|v| VehicleVersion::new(v).ok())
            .ok_or_else(|| corrupt("version"))?,
    })
}

/// A vehicle by ID.
pub(crate) fn load(conn: &Connection, id: &VehicleId) -> Result<Option<Vehicle>, Fault> {
    let r: Option<Row> = conn
        .query_row_cached(
            &format!("SELECT {COLUMNS} AND vehicle_id = ?1"),
            [id.as_str()],
            row,
        )
        .optional()
        .map_err(integrity)?;
    r.map(|r| vehicle(conn, r)).transpose()
}

/// `vehicle.get` by ID or plate.
pub(crate) fn lookup(conn: &Connection, by: &VehicleLookup) -> Result<Option<Vehicle>, Fault> {
    match by {
        VehicleLookup::Id(id) => load(conn, id),
        VehicleLookup::Plate(p) => {
            let r: Option<Row> = conn
                .query_row_cached(
                    &format!("SELECT {COLUMNS} AND plate = ?1"),
                    [p.as_str()],
                    row,
                )
                .optional()
                .map_err(integrity)?;
            r.map(|r| vehicle(conn, r)).transpose()
        }
    }
}

/// `vehicle.list`: the character's owned and keyed vehicles, and those of
/// its groups that admit its grade, above `after`.
pub(crate) fn page(
    conn: &Connection,
    character: &CharacterId,
    after: Option<&VehicleId>,
    limit: u32,
) -> Result<Vec<Vehicle>, Fault> {
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {COLUMNS} AND ((owner_kind = 'character' AND owner_id = ?1) \
             OR vehicle_id IN (SELECT vehicle_id FROM vehicle_keys WHERE character_id = ?1) \
             OR (owner_kind = 'group' AND EXISTS (SELECT 1 FROM character_groups g \
               WHERE g.character_id = ?1 AND g.group_id = v.owner_id AND g.grade >= v.min_grade))) \
             AND vehicle_id > ?2 ORDER BY vehicle_id LIMIT ?3"
        ))
        .map_err(integrity)?;
    let rows = stmt
        .query_map(
            params![
                character.as_str(),
                after.map_or("", VehicleId::as_str),
                limit
            ],
            row,
        )
        .map_err(integrity)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(integrity)?;
    rows.into_iter().map(|r| vehicle(conn, r)).collect()
}

/// Whether a vehicle holds `value` in `column`: a plate counts only on a
/// registered vehicle, a VIN or ID on any.
pub(crate) fn taken(conn: &Connection, column: &str, value: &str) -> Result<bool, Fault> {
    let live = if column == "plate" {
        " AND deregistered_at IS NULL"
    } else {
        ""
    };
    conn.query_row_cached(
        &format!("SELECT EXISTS (SELECT 1 FROM vehicles WHERE {column} = ?1{live})"),
        [value],
        |r| r.get(0),
    )
    .map_err(integrity)
}

/// The identity a registration derives from `seed`: its ID, its plate (the
/// first free plate from the derived index) and its VIN. `None` when no
/// plate is free within [`PLATE_PROBES`].
fn derive(
    conn: &Connection,
    settings: &VehicleSettings,
    seed: &str,
) -> Result<Option<(VehicleId, Plate, Vin)>, Fault> {
    let d = digest(&["fsx-vehicle", seed]);
    let mut id = [0u8; 16];
    id.copy_from_slice(&d[..16]);
    let id = VehicleId::from_bits(u128::from_be_bytes(id));
    let mut start = [0u8; 8];
    start.copy_from_slice(&d[16..24]);
    let start = u64::from_be_bytes(start);
    let space = settings.plate.space().max(1);
    let mut plate = None;
    for n in 0..PLATE_PROBES.min(space) {
        let candidate = settings.plate.nth(start.wrapping_add(n));
        if !taken(conn, "plate", candidate.as_str())? {
            plate = Some(candidate);
            break;
        }
    }
    let Some(plate) = plate else {
        return Ok(None);
    };
    for n in 0..8u32 {
        let bytes = digest(&["fsx-vin", seed, &n.to_string()]);
        let mut vin = [0u8; VIN_LEN];
        vin.copy_from_slice(&bytes[..VIN_LEN]);
        let vin = Vin::from_bytes(&vin);
        if !taken(conn, "vin", vin.as_str())? {
            if taken(conn, "vehicle_id", id.as_str())? {
                return Err(Fault::Integrity("a derived vehicle ID is taken".into()));
            }
            return Ok(Some((id, plate, vin)));
        }
    }
    Err(Fault::Integrity("no free VIN after 8 derivations".into()))
}

/// The result of a registration.
fn registered_json(v: &Vehicle) -> serde_json::Value {
    serde_json::json!({
        "vehicleId": v.id.as_str(),
        "plate": v.plate.as_str(),
        "vin": v.vin.as_str(),
        "model": v.model.as_str(),
        "owner": v.owner.id(),
        "ownerKind": v.owner.kind(),
        "class": v.class.as_str(),
        "stored": v.stored.to_string(),
        "version": v.version.to_string(),
    })
}

/// Insert a new vehicle at version 1 and its first journal row.
fn insert(tx: &Transaction<'_>, v: &Vehicle, key_id: i64, now: i64) -> Result<(), Fault> {
    expect_one(tx.execute_cached(
        "INSERT INTO vehicles (vehicle_id, model, plate, vin, owner_kind, owner_id, min_grade, \
         class, stored, props, version, registered_at, changed_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1, ?11, ?11)",
        params![
            v.id.as_str(),
            v.model.as_str(),
            v.plate.as_str(),
            v.vin.as_str(),
            v.owner.kind(),
            v.owner.id(),
            min_grade(&v.owner),
            v.class.as_str(),
            v.stored.to_string(),
            v.props.as_str(),
            now
        ],
    ))?;
    journal(tx, v, key_id, "register", now)
}

pub(crate) fn journal(
    tx: &Transaction<'_>,
    v: &Vehicle,
    key_id: i64,
    action: &str,
    now: i64,
) -> Result<(), Fault> {
    expect_one(tx.execute_cached(
        "INSERT INTO vehicle_changes (key_id, vehicle_id, action, version, owner_kind, owner_id, \
         plate, stored, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            key_id,
            v.id.as_str(),
            action,
            i64::try_from(v.version.get()).map_err(|_| corrupt("version"))?,
            v.owner.kind(),
            v.owner.id(),
            v.plate.as_str(),
            v.stored.to_string(),
            now
        ],
    ))
}

/// The class and storage a registration uses: the input's, or the
/// defaults. `INVALID_ARGUMENT` for a class or garage not configured.
fn placement(
    settings: &VehicleSettings,
    input: &RegisterVehicle,
) -> Result<(VehicleClass, Stored), Refusal> {
    let class = input.class.clone().unwrap_or_else(default_class);
    if !settings.classes.contains_key(&class) {
        return Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "class is not a configured storage class",
        ));
    }
    let stored = input
        .stored
        .clone()
        .unwrap_or_else(|| settings.default_stored());
    if !settings.knows(&stored) {
        return Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "stored names a garage that is not configured",
        ));
    }
    Ok((class, stored))
}

/// Durable `vehicle.register` under the resource's hourly `budget` for the
/// model.
pub(crate) fn register(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &RegisterVehicle,
    budget: u32,
    now: i64,
) -> Result<(Answer, Vec<VehicleEvent>), Fault> {
    let Some(settings) = s.vehicles().cloned() else {
        return Ok((Err(disabled()), Vec::new()));
    };
    let intent = input.intent();
    let (tx, actor) = match begin(s, scope, era, &intent, "vehicle.register")? {
        Begun::Go { tx, actor } => (tx, actor),
        Begun::Done(a) => return Ok((a, Vec::new())),
    };
    // After the receipt lookup: a stored outcome answers even if the
    // configuration changed since.
    let (class, stored) = match placement(&settings, input) {
        Ok(p) => p,
        Err(r) => return Ok((Err(r), Vec::new())),
    };
    let owner = input.owner(&actor);
    let resource = scope.resource.as_str();
    let entry = |status, reason, result| Entry {
        command: "vehicle.register",
        version: REGISTER_VERSION,
        intent: Some(&intent),
        status,
        reason,
        result,
        subject: Some(owner.id()),
    };
    let declined = |tx: &Transaction<'_>, reason| {
        record_key_by(
            tx,
            Key::of(scope),
            era,
            &entry(Status::Declined, Some(reason), None),
            None,
            now,
        )
    };
    let seed = crate::inventory::instances::seed(
        scope.actor.kind(),
        scope.actor.id(),
        resource,
        scope.operation.as_str(),
    );
    let mut events = Vec::new();
    let row = if !owner_exists(&tx, &owner)? {
        declined(&tx, ReceiptReason::RecipientUnavailable)?
    } else if spent(
        &tx,
        resource,
        "register_vehicles",
        input.model.as_str(),
        now,
    )? + 1
        > u64::from(budget)
    {
        declined(&tx, ReceiptReason::BudgetExceeded)?
    } else {
        match derive(&tx, &settings, &seed)? {
            None => declined(&tx, ReceiptReason::LimitExceeded)?,
            Some((id, plate, vin)) => {
                let v = Vehicle {
                    id,
                    model: input.model.clone(),
                    plate,
                    vin,
                    owner: owner.clone(),
                    keys: Keys::default(),
                    stored,
                    class,
                    props: input.props.clone().unwrap_or_else(Props::empty),
                    version: VehicleVersion::FIRST,
                };
                let result = registered_json(&v).to_string();
                let row = record_key_by(
                    &tx,
                    Key::of(scope),
                    era,
                    &entry(Status::Committed, None, Some(&result)),
                    None,
                    now,
                )?;
                insert(&tx, &v, row.key_id, now)?;
                spend(
                    &tx,
                    row.key_id,
                    resource,
                    "register_vehicles",
                    input.model.as_str(),
                    1,
                    now,
                )?;
                events.push(VehicleEvent::of(&v));
                row
            }
        }
    };
    commit(tx)?;
    Ok((
        Ok(crate::identity::receipt(&scope.operation, &row)?),
        events,
    ))
}

/// Whether a new owner exists: an active character, or a defined group.
pub(crate) fn owner_exists(conn: &Connection, owner: &VehicleOwner) -> Result<bool, Fault> {
    match owner {
        VehicleOwner::Character(c) => active(conn, c),
        VehicleOwner::Group { group, .. } => conn
            .query_row_cached(
                "SELECT EXISTS (SELECT 1 FROM group_definitions WHERE group_id = ?1)",
                [group.as_str()],
                |r| r.get(0),
            )
            .map_err(integrity),
    }
}

/// What an actor may do with a vehicle: (admitted: store it and open its
/// containers; owns: transfer it and set its keys). A group's member
/// at the vehicle's minimum grade is admitted; one at the group's manager
/// grade owns it. A resource-level change has no actor: neither.
fn rights(
    conn: &Connection,
    v: &Vehicle,
    actor: Option<&CharacterId>,
) -> Result<(bool, bool), Fault> {
    let Some(actor) = actor else {
        return Ok((false, false));
    };
    Ok(match &v.owner {
        VehicleOwner::Character(o) => (v.admits(actor, None), o == actor),
        VehicleOwner::Group { group, .. } => {
            let grade = crate::groups::grade_of(conn, actor.as_str(), group)?;
            let manager: Option<i64> = conn
                .query_row_cached(
                    "SELECT manager_min_grade FROM group_definitions WHERE group_id = ?1",
                    [group.as_str()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(integrity)?;
            let manages = grade
                .zip(manager)
                .is_some_and(|(g, m)| i64::from(g.get()) >= m);
            (v.admits(actor, grade), manages)
        }
    })
}

/// The command, schema version, journal action and canonical tuple of a
/// change.
fn describe(change: &VehicleChange) -> (&'static str, &'static str, &'static str, String) {
    match change {
        VehicleChange::Store(c) => ("vehicle.setStored", STORE_VERSION, "stored", c.intent()),
        VehicleChange::Props(c) => ("vehicle.setProps", PROPS_VERSION, "props", c.intent()),
        VehicleChange::Transfer(c) => {
            ("vehicle.transfer", TRANSFER_VERSION, "transfer", c.intent())
        }
        VehicleChange::Keys(c) => ("vehicle.setKeys", KEYS_VERSION, "keys", c.intent()),
        VehicleChange::Plate(c) => ("vehicle.setPlate", PLATE_VERSION, "plate", c.intent()),
        VehicleChange::Deregister(c) => (
            "vehicle.deregister",
            DEREGISTER_VERSION,
            "deregister",
            c.intent(),
        ),
    }
}

/// The vehicle after a planned change at `version`.
fn changed(v: &Vehicle, change: &VehicleChange, version: VehicleVersion) -> Vehicle {
    let mut next = v.clone();
    next.version = version;
    match change {
        VehicleChange::Store(c) => next.stored = c.stored.clone(),
        VehicleChange::Props(c) => next.props = c.props.clone(),
        VehicleChange::Transfer(c) => {
            next.owner = c.to.clone();
            next.keys = Keys::default();
        }
        VehicleChange::Keys(c) => next.keys = c.keys.clone(),
        VehicleChange::Plate(c) => next.plate = c.plate.clone(),
        VehicleChange::Deregister(_) => {}
    }
    next
}

/// Write a planned change: the guarded row update and, when they change,
/// the key holders.
pub(crate) fn write(
    tx: &Transaction<'_>,
    before: &Vehicle,
    after: &Vehicle,
    deregister: bool,
    now: i64,
) -> Result<(), Fault> {
    let version = |v: VehicleVersion| i64::try_from(v.get()).map_err(|_| corrupt("version"));
    expect_one(tx.execute_cached(
        "UPDATE vehicles SET owner_kind = ?1, owner_id = ?2, min_grade = ?3, plate = ?4, \
         stored = ?5, props = ?6, version = ?7, changed_at = ?8, deregistered_at = ?9 \
         WHERE vehicle_id = ?10 AND version = ?11 AND deregistered_at IS NULL",
        params![
            after.owner.kind(),
            after.owner.id(),
            min_grade(&after.owner),
            after.plate.as_str(),
            after.stored.to_string(),
            after.props.as_str(),
            version(after.version)?,
            now,
            deregister.then_some(now),
            after.id.as_str(),
            version(before.version)?
        ],
    ))?;
    if before.keys != after.keys {
        tx.execute_cached(
            "DELETE FROM vehicle_keys WHERE vehicle_id = ?1",
            [after.id.as_str()],
        )
        .map_err(integrity)?;
        for c in after.keys.holders() {
            expect_one(tx.execute_cached(
                "INSERT INTO vehicle_keys (vehicle_id, character_id) VALUES (?1, ?2)",
                params![after.id.as_str(), c.as_str()],
            ))?;
        }
    }
    Ok(())
}

/// Durable `vehicle.setStored`, `setProps`, `transfer` and `setKeys`.
pub(crate) fn change(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    change: &VehicleChange,
    store_any: bool,
    now: i64,
) -> Result<(Answer, Vec<VehicleEvent>), Fault> {
    let Some(settings) = s.vehicles().cloned() else {
        return Ok((Err(disabled()), Vec::new()));
    };
    let (command, version, action, intent) = describe(change);
    // A session's character, or none for a resource-level change.
    let actor = match &scope.actor {
        Actor::Character(c) => Some(c.clone()),
        _ => None,
    };
    let tx = match crate::money::begin(s, scope, era, &intent)? {
        crate::money::Begun::Fresh { tx } => tx,
        crate::money::Begun::Answered(a) => return Ok((a, Vec::new())),
    };
    if let VehicleChange::Store(c) = change
        && !settings.knows(&c.stored)
    {
        return Ok((
            Err(Refusal::new(
                ErrorCode::InvalidArgument,
                "stored names a garage that is not configured",
            )),
            Vec::new(),
        ));
    }
    let Some(vehicle) = load(&tx, change.vehicle())? else {
        return Ok((Err(unknown()), Vec::new()));
    };
    let (admitted, owns) = rights(&tx, &vehicle, actor.as_ref())?;
    let planned = match change {
        VehicleChange::Store(c) => c.plan(&vehicle, admitted, store_any),
        VehicleChange::Props(c) => c.plan(&vehicle),
        VehicleChange::Transfer(c) => {
            let live = owner_exists(&tx, &c.to)?;
            c.plan(&vehicle, owns, live)
        }
        VehicleChange::Keys(c) => {
            let mut live = true;
            for h in c.keys.holders() {
                live &= active(&tx, h)?;
            }
            c.plan(&vehicle, owns, live)
        }
        VehicleChange::Plate(c) => {
            let taken = taken(&tx, "plate", c.plate.as_str())?;
            c.plan(&vehicle, taken)
        }
        VehicleChange::Deregister(c) => {
            let holds = crate::vehicles_ext::parts_hold_items(&tx, &vehicle.id)?;
            c.plan(&vehicle, holds)
        }
    };
    let entry = |status, reason, result| Entry {
        command,
        version,
        intent: Some(&intent),
        status,
        reason,
        result,
        subject: Some(vehicle.id.as_str()),
    };
    let mut events = Vec::new();
    let row = match planned {
        Err(reason) => record_key_by(
            &tx,
            Key::of(scope),
            era,
            &entry(Status::Declined, Some(reason), None),
            None,
            now,
        )?,
        Ok(next) => {
            let after = changed(&vehicle, change, next);
            let deregister = matches!(change, VehicleChange::Deregister(_));
            write(&tx, &vehicle, &after, deregister, now)?;
            let mut result = serde_json::json!({
                "vehicleId": after.id.as_str(),
                "version": after.version.to_string(),
                "owner": after.owner.id(),
                "ownerKind": after.owner.kind(),
                "plate": after.plate.as_str(),
                "stored": after.stored.to_string(),
                "keys": after.keys.holders().iter().map(CharacterId::as_str).collect::<Vec<_>>(),
            });
            if deregister {
                result["deregistered"] = true.into();
            }
            let result = result.to_string();
            let row = record_key_by(
                &tx,
                Key::of(scope),
                era,
                &entry(Status::Committed, None, Some(&result)),
                None,
                now,
            )?;
            journal(&tx, &after, row.key_id, action, now)?;
            let mut event = VehicleEvent::of(&after);
            event.deregistered = deregister;
            events.push(event);
            row
        }
    };
    commit(tx)?;
    Ok((
        Ok(crate::identity::receipt(&scope.operation, &row)?),
        events,
    ))
}

/// What `fsx-server vehicles give` did.
#[derive(Clone, Debug, PartialEq)]
pub struct Given {
    pub operation: OperationId,
    pub sequence: u64,
    /// The registration result: the vehicle's ID, plate, VIN and placement.
    pub result: serde_json::Value,
    /// True when this give had already been done: nothing changed now.
    pub duplicate: bool,
}

/// The give key: SHA-256 over the length-prefixed character, model and
/// reason, as hex. Like an issuance's grant key it is permanent: the same
/// give, in any era and by any operator, answers with the original.
pub fn give_key(character: &CharacterId, model: &Model, reason: &str) -> String {
    digest(&[
        "fsx-vehicles-give",
        character.as_str(),
        model.as_str(),
        reason,
    ])
    .iter()
    .map(|b| format!("{b:02x}"))
    .collect()
}

/// Register a vehicle of `model` for `character` offline, on behalf of
/// `operator`: class `default`, stored in the default garage, empty props.
/// Its operation ID is `op.<era>.<first 32 hex of the give key>`; an
/// earlier give under the same key, in any era, answers with its receipt
/// and writes nothing. The caller holds the world lock and runs this
/// inside an offline grant.
#[allow(clippy::too_many_arguments)]
pub fn give(
    tx: &Transaction<'_>,
    era: &EraId,
    settings: &VehicleSettings,
    character: &CharacterId,
    model: &Model,
    reason: &str,
    operator: &OperatorName,
    now: i64,
) -> Result<Given, StorageError> {
    let fault = |f: Fault| StorageError::Failed(f.to_string());
    let refused = |m: String| StorageError::Refused(m);
    let key = give_key(character, model, reason);
    let tail = &key[..32];
    let earlier: Option<(String, String, Option<String>, i64)> = tx
        .query_row_cached(
            "SELECT k.operation_id, r.status, r.result, r.sequence FROM operation_keys k \
             JOIN operation_receipts r ON r.key_id = k.key_id \
             WHERE k.actor_kind = 'character' AND k.actor_id = ?1 AND k.resource = ?2 \
             AND r.command = 'vehicle.register' AND substr(k.operation_id, -32) = ?3",
            params![character.as_str(), OPERATOR, tail],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(|e| StorageError::failed("vehicles give", e))?;
    if let Some((op, status, result, sequence)) = earlier {
        let result = match (status.as_str(), result) {
            ("committed", Some(r)) => serde_json::from_str(&r)
                .map_err(|_| StorageError::Failed("stored give result is invalid".into()))?,
            ("committed", None) => {
                return Err(refused(
                    "this give was already done; its era was pruned, so its receipt is no longer available; nothing was registered".into(),
                ));
            }
            _ => {
                return Err(refused(
                    "this give key was settled without a registration; choose another reason"
                        .into(),
                ));
            }
        };
        return Ok(Given {
            operation: OperationId::parse(&op)
                .map_err(|_| StorageError::Failed("stored operation ID is invalid".into()))?,
            sequence: u64::try_from(sequence)
                .map_err(|_| StorageError::Failed("stored sequence is invalid".into()))?,
            result,
            duplicate: true,
        });
    }
    if !active(tx, character).map_err(fault)? {
        return Err(refused(crate::characters::unknown(character.as_str())));
    }
    let operation = OperationId::parse(&format!("op.{}.{tail}", era.as_str()))
        .map_err(|e| StorageError::Failed(format!("give operation ID: {e}")))?;
    let input = RegisterVehicle {
        character: Some(character.clone()),
        group: None,
        model: model.clone(),
        props: None,
        class: None,
        stored: None,
    };
    let (class, stored) =
        placement(settings, &input).map_err(|r| StorageError::Refused(r.message.into()))?;
    let scope = Scope {
        actor: Actor::Character(character.clone()),
        resource: fsx_types::ResourceName::parse(OPERATOR)
            .map_err(|e| StorageError::Failed(format!("operator resource: {e}")))?,
        operation: operation.clone(),
    };
    let Some((id, plate, vin)) = derive(tx, settings, &key).map_err(fault)? else {
        return Err(refused(
            "no free plate is left in the plate pattern; widen [vehicles] plate_pattern".into(),
        ));
    };
    let v = Vehicle {
        id,
        model: model.clone(),
        plate,
        vin,
        owner: VehicleOwner::Character(character.clone()),
        keys: Keys::default(),
        stored,
        class,
        props: Props::empty(),
        version: VehicleVersion::FIRST,
    };
    let result = registered_json(&v);
    let text = result.to_string();
    let intent = input.intent();
    let row = record_key_by(
        tx,
        Key::of(&scope),
        era,
        &Entry {
            command: "vehicle.register",
            version: REGISTER_VERSION,
            intent: Some(&intent),
            status: Status::Committed,
            reason: None,
            result: Some(&text),
            subject: Some(character.as_str()),
        },
        Some(operator),
        now,
    )
    .map_err(fault)?;
    insert(tx, &v, row.key_id, now).map_err(fault)?;
    Ok(Given {
        operation,
        sequence: u64::try_from(row.sequence)
            .map_err(|_| StorageError::Failed("sequence is invalid".into()))?,
        result,
        duplicate: false,
    })
}

/// Independent vehicle checks for `fsx-server reconcile`: each query returns
/// one TEXT column per offending row.
pub(crate) const CHECKS: &[(&str, &str)] = &[
    (
        // A vehicle's version counts its journal rows, and its last row
        // shows its owner, plate and storage, and whether it left.
        "vehicleVersionsMatchTheirJournal",
        "SELECT v.vehicle_id FROM vehicles v WHERE v.version <> \
         (SELECT count(*) FROM vehicle_changes c WHERE c.vehicle_id = v.vehicle_id) \
         OR NOT EXISTS (SELECT 1 FROM vehicle_changes c WHERE c.vehicle_id = v.vehicle_id \
           AND c.version = v.version AND c.owner_kind = v.owner_kind \
           AND c.owner_id = v.owner_id AND c.plate = v.plate AND c.stored = v.stored \
           AND (c.action = 'deregister') = (v.deregistered_at IS NOT NULL)) \
         ORDER BY v.vehicle_id",
    ),
    (
        // Each journal row belongs to a committed receipt of its command.
        "vehicleChangesHaveCommittedReceipts",
        "SELECT CAST(c.change_id AS TEXT) FROM vehicle_changes c \
         LEFT JOIN operation_receipts r ON r.key_id = c.key_id \
         WHERE r.status IS NOT 'committed' OR r.command IS NOT CASE c.action \
           WHEN 'register' THEN 'vehicle.register' WHEN 'stored' THEN 'vehicle.setStored' \
           WHEN 'props' THEN 'vehicle.setProps' WHEN 'transfer' THEN 'vehicle.transfer' \
           WHEN 'keys' THEN 'vehicle.setKeys' WHEN 'plate' THEN 'vehicle.setPlate' \
           WHEN 'deregister' THEN 'vehicle.deregister' ELSE 'vehicle.restart' END \
         ORDER BY c.change_id",
    ),
    (
        // Each committed vehicle command but a restart run changed one
        // vehicle once, as its intent says: a registration of its model for
        // the owner it names, a storage change to its place, a transfer to
        // its recipient, a plate change to its plate. A transfer or a key
        // change was by a character, or a resource-level change by none.
        "vehicleReceiptsMatchTheirIntents",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         JOIN operation_keys k ON k.key_id = r.key_id \
         WHERE r.command GLOB 'vehicle.*' AND r.command <> 'vehicle.restart' \
         AND r.status = 'committed' AND ( \
           (SELECT count(*) FROM vehicle_changes c WHERE c.key_id = r.key_id) <> 1 \
           OR EXISTS (SELECT 1 FROM vehicle_changes c JOIN vehicles v ON v.vehicle_id = c.vehicle_id \
             WHERE c.key_id = r.key_id AND ( \
               (c.action IN ('transfer', 'keys') AND k.actor_kind IS NOT 'character') \
               OR (c.action IN ('plate', 'deregister') AND k.actor_id NOT GLOB 'resource:*') \
               OR (r.pruned_at IS NULL AND ( \
                 (c.action = 'register' AND (v.model IS NOT json_extract(r.intent, '$[3]') \
                   OR c.owner_id IS NOT coalesce(json_extract(r.intent, '$[7]'), \
                     json_extract(r.intent, '$[2]'), k.actor_id) \
                   OR v.vehicle_id IS NOT json_extract(r.result, '$.vehicleId') \
                   OR v.vin IS NOT json_extract(r.result, '$.vin'))) \
                 OR (c.action <> 'register' \
                   AND c.vehicle_id IS NOT json_extract(r.intent, '$[2]')) \
                 OR (c.action = 'stored' AND c.stored IS NOT json_extract(r.intent, '$[3]')) \
                 OR (c.action = 'plate' AND c.plate IS NOT json_extract(r.intent, '$[3]')) \
                 OR (c.action = 'transfer' AND (c.owner_id IS NOT json_extract(r.intent, '$[3]') \
                   OR c.owner_kind IS NOT coalesce(json_extract(r.intent, '$[5]'), \
                     'character')))))))) \
         ORDER BY r.sequence",
    ),
    (
        // A restart run moved only vehicles that were out, each once,
        // to a garage or the impound.
        "restartsMovedVehiclesLeftOut",
        "SELECT CAST(c.change_id AS TEXT) FROM vehicle_changes c \
         WHERE c.action = 'restart' AND (c.stored = 'out' \
           OR (SELECT p.stored FROM vehicle_changes p WHERE p.vehicle_id = c.vehicle_id \
               AND p.version = c.version - 1) IS NOT 'out' \
           OR (SELECT count(*) FROM vehicle_changes o WHERE o.key_id = c.key_id \
               AND o.vehicle_id = c.vehicle_id) <> 1) \
         ORDER BY c.change_id",
    ),
    (
        // A gameplay registration spends its resource's budget once; an
        // operator's spends none.
        "registrationsSpendTheirBudget",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         JOIN operation_keys k ON k.key_id = r.key_id \
         WHERE r.command = 'vehicle.register' AND r.status = 'committed' \
         AND (SELECT count(*) FROM grant_spends g WHERE g.key_id = r.key_id) \
           <> (k.resource <> 'fsx-operator') ORDER BY r.sequence",
    ),
    (
        // A vehicle container is a trunk or glovebox of a vehicle, and a
        // deregistered vehicle's are empty.
        "vehicleContainersBelongToVehicles",
        "SELECT CAST(c.container_id AS TEXT) FROM containers c WHERE c.kind = 'vehicle' \
         AND (NOT EXISTS (SELECT 1 FROM vehicles v WHERE v.vehicle_id = c.vehicle_id) \
           OR (EXISTS (SELECT 1 FROM vehicles v WHERE v.vehicle_id = c.vehicle_id \
                 AND v.deregistered_at IS NOT NULL) \
               AND EXISTS (SELECT 1 FROM item_stacks s WHERE s.container_id = c.container_id))) \
         ORDER BY c.container_id",
    ),
    (
        // A character owner is a character; a registered plate is unique.
        "vehicleOwnersAndPlatesAreValid",
        "SELECT v.vehicle_id FROM vehicles v WHERE (v.owner_kind = 'character' \
           AND NOT EXISTS (SELECT 1 FROM characters c WHERE c.character_id = v.owner_id)) \
           OR (v.deregistered_at IS NULL AND (SELECT count(*) FROM vehicles o \
               WHERE o.plate = v.plate AND o.deregistered_at IS NULL) <> 1) \
         ORDER BY v.vehicle_id",
    ),
];

/// Vehicle totals for a reconcile report.
pub(crate) const TOTALS: &[(&str, &str)] = &[
    ("vehicles", "SELECT count(*) FROM vehicles"),
    (
        "deregistered",
        "SELECT count(*) FROM vehicles WHERE deregistered_at IS NOT NULL",
    ),
    ("changes", "SELECT count(*) FROM vehicle_changes"),
    ("keyHolders", "SELECT count(*) FROM vehicle_keys"),
    ("grantSpends", "SELECT count(*) FROM grant_spends"),
];
