// SPDX-License-Identifier: GPL-3.0-only
//! Stack inventory storage.
//!
//! Bags open empty inside `character.create`. `inventory.list` reads one
//! page of a bag with its version. `inventory.move` follows the receipt
//! algorithm of `identity.rs`: receipt lookup first, era check, then the
//! domain plan, one sequence per new terminal outcome, guarded row writes,
//! one version step, one movement row linked to the permanent operation key,
//! commit once. The row helpers here (`load_bag`, `write_changes`,
//! `advance`, `insert_movement`) are the primitives the shop checkout reuses,
//! and the stash, drop and give commands in `transfer.rs`, `drops.rs` and
//! `give.rs` build on them.

pub(crate) mod capacity;
pub mod catalog;
pub(crate) mod container_items;
pub(crate) mod containers;
pub mod drops;
mod give;
pub mod grants;
pub(crate) mod instances;
pub mod issue;
pub mod reconcile;
pub(crate) mod runtime;
pub mod stashes;
mod transfer;

use crate::cached::Cached;
use crate::identity::{
    Entry, SqliteStorage, expect_one, find, integrity, outside_era, receipt, record,
};
use crate::tx::Transaction;
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::{Actor, BagPage, BagSummary, Scope, StackView};
use fsx_domain::inventory::{
    Change, ContainerLimits, ContainerSlot, ContainerVersion, Contents, ItemId, ItemSpec,
    MOVE_VERSION, MoveStack, Stack,
};
use fsx_domain::items::{ItemInstanceId, Metadata};
use fsx_types::{CharacterId, EraId, ErrorCode};
use rusqlite::{Connection, OptionalExtension, params};

/// A character's bag as read inside a transaction.
pub(crate) struct Bag {
    pub(crate) id: i64,
    pub(crate) version: ContainerVersion,
    pub(crate) contents: Contents,
}

fn corrupt(what: &str) -> Fault {
    Fault::Integrity(format!("stored inventory has an invalid {what}"))
}

fn disabled() -> Refusal {
    Refusal::new(ErrorCode::Unsupported, "inventory is not enabled")
}

/// Open the empty bag of a new character with the configured limits. Runs
/// inside the `character.create` transaction.
pub(crate) fn open_bag(
    tx: &Transaction<'_>,
    character: &CharacterId,
    now: i64,
) -> Result<(), Fault> {
    let limits: Option<(i64, i64)> = tx
        .query_row_cached(
            "SELECT bag_slot_limit, bag_mass_limit_g FROM inventory_settings WHERE singleton = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(integrity)?;
    let Some((slots, mass)) = limits else {
        return Err(Fault::Integrity(
            "inventory is enabled but its catalog was never synced".into(),
        ));
    };
    expect_one(tx.execute_cached(
        "INSERT INTO containers (kind, character_id, slot_limit, mass_limit_g, opening_version, version, created_at) \
         VALUES ('bag', ?1, ?2, ?3, 1, 1, ?4)",
        params![character.as_str(), slots, mass, now],
    ))
}

fn version_of(stored: i64) -> Result<ContainerVersion, Fault> {
    u64::try_from(stored)
        .ok()
        .and_then(|v| ContainerVersion::new(v).ok())
        .ok_or_else(|| corrupt("container version"))
}

pub(crate) fn sql_version(v: ContainerVersion) -> Result<i64, Fault> {
    i64::try_from(v.get()).map_err(|_| corrupt("container version"))
}

/// The bag of `character`, with every stack and its item's current spec.
pub(crate) fn load_bag(conn: &Connection, character: &CharacterId) -> Result<Option<Bag>, Fault> {
    // Cached: every inventory write and summary reads it.
    let row: Option<(i64, i64, u32, u32)> = conn
        .prepare_cached(
            "SELECT container_id, version, slot_limit, mass_limit_g FROM containers \
             WHERE kind = 'bag' AND character_id = ?1",
        )
        .and_then(|mut st| {
            st.query_row([character.as_str()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
        })
        .optional()
        .map_err(integrity)?;
    let Some((id, version, slots, mass)) = row else {
        return Ok(None);
    };
    let limits = ContainerLimits::new(slots, mass).map_err(|_| corrupt("container limit"))?;
    Ok(Some(Bag {
        id,
        version: version_of(version)?,
        contents: load_contents(conn, id, limits)?,
    }))
}

/// An item's spec from its stored definition row.
pub(crate) fn spec_of(mass: u32, limit: u32, unique: bool) -> Result<ItemSpec, Fault> {
    let spec = if unique {
        ItemSpec::unique(mass).ok().filter(|_| limit == 1)
    } else {
        ItemSpec::new(mass, limit).ok()
    };
    spec.ok_or_else(|| corrupt("item definition"))
}

/// Every stack of a container in slot order, validated against its limits.
pub(crate) fn load_contents(
    conn: &Connection,
    container: i64,
    limits: ContainerLimits,
) -> Result<Contents, Fault> {
    type Raw = (u32, String, u32, u32, u32, bool, Option<String>);
    let mut stmt = conn
        .prepare_cached(
            "SELECT s.slot, s.item_id, s.quantity, d.mass_g, d.stack_limit, d.unique_instances, \
             s.instance_id FROM item_stacks s JOIN item_definitions d ON d.item_id = s.item_id \
             WHERE s.container_id = ?1 ORDER BY s.slot",
        )
        .map_err(integrity)?;
    let rows = stmt
        .query_map([container], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })
        .map_err(integrity)?
        .collect::<Result<Vec<Raw>, _>>()
        .map_err(integrity)?;
    let stacks = rows
        .into_iter()
        .map(|(slot, item, quantity, mass, limit, unique, instance)| {
            Ok(Stack {
                slot: ContainerSlot::new(slot).map_err(|_| corrupt("slot"))?,
                item: ItemId::parse(&item).map_err(|_| corrupt("item"))?,
                quantity,
                spec: spec_of(mass, limit, unique)?,
                instance: instance
                    .map(|i| ItemInstanceId::parse(&i).map_err(|_| corrupt("instance")))
                    .transpose()?,
            })
        })
        .collect::<Result<Vec<_>, Fault>>()?;
    Contents::new(limits, stacks)
        .map_err(|c| Fault::Integrity(format!("stored container: {}", c.0)))
}

/// The current spec of a defined item.
pub(crate) fn item_spec(conn: &Connection, item: &ItemId) -> Result<Option<ItemSpec>, Fault> {
    let row: Option<(u32, u32, bool)> = conn
        .query_row_cached(
            "SELECT mass_g, stack_limit, unique_instances FROM item_definitions WHERE item_id = ?1",
            [item.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(integrity)?;
    row.map(|(mass, limit, unique)| spec_of(mass, limit, unique))
        .transpose()
}

/// The containers of stash `?1`, as SQL: its shared container and each
/// character's, each found through its partial index
/// (`containers_one_shared_stash`, `containers_one_character_stash`). A
/// plain `kind = 'stash' AND stash_id = ?1` matches neither index's
/// condition and scans every container of the world.
macro_rules! stash_containers {
    () => {
        "SELECT container_id FROM containers \
         WHERE kind = 'stash' AND stash_id = ?1 AND character_id IS NULL \
         UNION ALL SELECT container_id FROM containers \
         WHERE kind = 'stash' AND stash_id = ?1 AND character_id IS NOT NULL"
    };
}
pub(crate) use stash_containers;

/// One write with a cached statement: these run in nearly every inventory
/// commit (often once per slot), and preparing them anew compiles the
/// tables' triggers each time. Same SQL, parameters and result.
fn cached(
    tx: &Transaction<'_>,
    sql: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<usize> {
    tx.prepare_cached(sql)?.execute(params)
}

/// Apply planned slot changes with guarded writes: each statement must match
/// the exact prior row, a unique stack's instance included. Emptied stacks
/// are deleted. Removals run before additions, so an instance moving
/// inside one container never sits in two stacks at once.
pub(crate) fn write_changes(
    tx: &Transaction<'_>,
    container: i64,
    changes: &[Change],
) -> Result<(), Fault> {
    let (down, up): (Vec<&Change>, Vec<&Change>) = changes.iter().partition(|c| c.after < c.before);
    for c in down.into_iter().chain(up) {
        let (slot, item) = (c.slot.get(), c.item.as_str());
        let instance = c.instance.as_ref().map(ItemInstanceId::as_str);
        match (c.before, c.after) {
            (0, 0) => {}
            (0, after) => expect_one(cached(
                tx,
                "INSERT INTO item_stacks (container_id, slot, item_id, quantity, instance_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![container, slot, item, after, instance],
            ))?,
            (before, 0) => expect_one(cached(
                tx,
                "DELETE FROM item_stacks WHERE container_id = ?1 AND slot = ?2 AND item_id = ?3 \
                 AND quantity = ?4 AND instance_id IS ?5",
                params![container, slot, item, before, instance],
            ))?,
            (before, after) => expect_one(cached(
                tx,
                "UPDATE item_stacks SET quantity = ?1 WHERE container_id = ?2 AND slot = ?3 \
                 AND item_id = ?4 AND quantity = ?5 AND instance_id IS ?6",
                params![after, container, slot, item, before, instance],
            ))?,
        }
    }
    Ok(())
}

/// Advance a changed container's version once, guarded by the version read.
pub(crate) fn advance(
    tx: &Transaction<'_>,
    container: i64,
    version: ContainerVersion,
) -> Result<ContainerVersion, Fault> {
    let next = version
        .next()
        .ok_or_else(|| Fault::Integrity("container version overflow".into()))?;
    expect_one(cached(
        tx,
        "UPDATE containers SET version = ?1 WHERE container_id = ?2 AND version = ?3",
        params![sql_version(next)?, container, sql_version(version)?],
    ))?;
    Ok(next)
}

/// One stock movement of one operation. A transfer names both containers;
/// issuance has no source and carries its reason and grant key. A unique
/// item's movement lists the instances it moved, one per unit.
pub(crate) struct Movement<'a> {
    pub(crate) key_id: i64,
    pub(crate) item: &'a ItemId,
    pub(crate) quantity: u32,
    pub(crate) source: Option<i64>,
    pub(crate) destination: Option<i64>,
    pub(crate) reason: Option<&'a str>,
    pub(crate) grant_key: Option<&'a str>,
    pub(crate) instances: &'a [ItemInstanceId],
}

/// Insert one movement and its instance rows; returns the movement's ID.
pub(crate) fn insert_movement(tx: &Transaction<'_>, m: &Movement<'_>) -> Result<i64, Fault> {
    expect_one(cached(
        tx,
        "INSERT INTO stock_movements \
         (key_id, item_id, quantity, source_id, destination_id, reason, grant_key) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            m.key_id,
            m.item.as_str(),
            m.quantity,
            m.source,
            m.destination,
            m.reason,
            m.grant_key
        ],
    ))?;
    let movement = tx.last_insert_rowid();
    if m.instances.is_empty() {
        return Ok(movement);
    }
    if u32::try_from(m.instances.len()).ok() != Some(m.quantity) {
        return Err(Fault::Integrity(
            "a unique movement lists one instance per unit".into(),
        ));
    }
    for i in m.instances {
        expect_one(cached(
            tx,
            "INSERT INTO instance_movements (movement_id, instance_id) VALUES (?1, ?2)",
            params![movement, i.as_str()],
        ))?;
    }
    Ok(movement)
}

/// The instances a set of changes moves out of their slots.
pub(crate) fn moved(changes: &[Change]) -> Vec<ItemInstanceId> {
    changes
        .iter()
        .filter(|c| c.after < c.before)
        .filter_map(|c| c.instance.clone())
        .collect()
}

/// The affected slots of a result, ascending: each slot's item and its
/// quantity afterwards, 0 for a slot left empty.
pub(crate) fn slots_json(changes: &[Change]) -> serde_json::Value {
    let mut sorted: Vec<&Change> = changes.iter().collect();
    sorted.sort_by_key(|c| c.slot);
    sorted
        .iter()
        .map(|c| {
            serde_json::json!({
                "slot": c.slot.get(),
                "itemId": c.item.as_str(),
                "quantity": c.after,
            })
        })
        .collect()
}

/// Add a moved unique stack's `instanceId` and `metadata` to a result.
/// Nothing for a fungible stack.
pub(crate) fn with_instance(
    conn: &Connection,
    result: &mut serde_json::Value,
    instance: Option<&ItemInstanceId>,
) -> Result<(), Fault> {
    if let Some(i) = instance {
        let metadata = instances::metadata(conn, i)?;
        result["instanceId"] = i.as_str().into();
        result["metadata"] = metadata.value().clone();
    }
    Ok(())
}

/// `inventory.list` storage read.
pub(crate) fn page(
    s: &mut SqliteStorage,
    character: &CharacterId,
    after: u32,
    limit: u32,
) -> Result<Result<BagPage, Refusal>, Fault> {
    if !s.modules().inventory {
        return Ok(Err(disabled()));
    }
    let conn = s.connection();
    let bag: Option<(i64, i64)> = conn
        .query_row_cached(
            "SELECT container_id, version FROM containers WHERE kind = 'bag' AND character_id = ?1",
            [character.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(integrity)?;
    let Some((id, version)) = bag else {
        return Err(Fault::Integrity("a ready character has no bag".into()));
    };
    Ok(Ok(BagPage {
        version: version_of(version)?,
        stacks: stack_views(conn, id, after, limit)?,
    }))
}

/// Stacks of a container above `after`, in slot order, with labels and,
/// for unique stacks, their instance and its metadata.
pub(crate) fn stack_views(
    conn: &Connection,
    container: i64,
    after: u32,
    limit: u32,
) -> Result<Vec<StackView>, Fault> {
    type Raw = (u32, String, String, u32, Option<String>, Option<String>);
    let mut stmt = conn
        .prepare_cached(
            "SELECT s.slot, s.item_id, d.label, s.quantity, s.instance_id, i.metadata \
             FROM item_stacks s JOIN item_definitions d ON d.item_id = s.item_id \
             LEFT JOIN item_instances i ON i.instance_id = s.instance_id \
             WHERE s.container_id = ?1 AND s.slot > ?2 ORDER BY s.slot LIMIT ?3",
        )
        .map_err(integrity)?;
    let rows = stmt
        .query_map(params![container, after, limit], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .map_err(integrity)?
        .collect::<Result<Vec<Raw>, _>>()
        .map_err(integrity)?;
    rows.into_iter()
        .map(|(slot, item, label, quantity, instance, metadata)| {
            let instance = match (instance, metadata) {
                (None, _) => None,
                (Some(i), Some(m)) => Some((
                    ItemInstanceId::parse(&i).map_err(|_| corrupt("instance"))?,
                    Metadata::parse(&m).map_err(|_| corrupt("instance metadata"))?,
                )),
                (Some(_), None) => return Err(corrupt("instance")),
            };
            Ok(StackView {
                slot: ContainerSlot::new(slot).map_err(|_| corrupt("slot"))?,
                item: ItemId::parse(&item).map_err(|_| corrupt("item"))?,
                label,
                quantity,
                instance,
            })
        })
        .collect()
}

/// The occupancy of a character's bag for its projected view.
pub(crate) fn summary(
    s: &mut SqliteStorage,
    character: &CharacterId,
) -> Result<Result<BagSummary, Refusal>, Fault> {
    if !s.modules().inventory {
        return Ok(Err(disabled()));
    }
    let Some(bag) = load_bag(s.connection(), character)? else {
        return Err(Fault::Integrity("a selected character has no bag".into()));
    };
    let limits = bag.contents.limits();
    let slots_used = u32::try_from(bag.contents.stacks().len()).map_err(|_| corrupt("slot"))?;
    Ok(Ok(BagSummary {
        slots_used,
        slot_limit: limits.slot_limit(),
        mass_g: bag.contents.mass_g(),
        mass_limit_g: limits.mass_limit_g(),
    }))
}

fn move_entry<'a>(
    intent: &'a str,
    character: &'a CharacterId,
    status: Status,
    reason: Option<fsx_types::ReceiptReason>,
    result: Option<&'a str>,
) -> Entry<'a> {
    Entry {
        command: "inventory.move",
        version: MOVE_VERSION,
        intent: Some(intent),
        status,
        reason,
        result,
        subject: Some(character.as_str()),
    }
}

/// Durable `inventory.move`.
pub(crate) fn apply_move(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &MoveStack,
    now: i64,
) -> Result<Answer, Fault> {
    if !s.modules().inventory {
        return Ok(Err(disabled()));
    }
    let intent = input.intent();
    let low = s.low_space();
    let tx = match s.begin()? {
        Ok(tx) => tx,
        Err(r) => return Ok(Err(r)),
    };
    // Receipt first: a cancelled key stays cancelled; an identical tuple
    // returns the stored outcome; a different tuple is a conflict.
    if let Some(row) = find(&tx, scope)? {
        if row.status == "cancelled" || row.intent.as_deref() == Some(intent.as_str()) {
            return Ok(Ok(receipt(&scope.operation, &row)?));
        }
        return Ok(Err(Refusal::new(
            ErrorCode::IdConflict,
            "operation ID reused with different input",
        )));
    }
    if scope.operation.era() != *era {
        return Ok(Err(outside_era()));
    }
    if let Some(r) = low {
        return Ok(Err(r));
    }
    let Actor::Character(character) = &scope.actor else {
        return Err(Fault::Integrity(
            "inventory.move without a character actor".into(),
        ));
    };
    let Some(bag) = load_bag(&tx, character)? else {
        return Err(Fault::Integrity("a ready character has no bag".into()));
    };
    let row = match input.plan(&bag.contents, bag.version) {
        Err(reason) => record(
            &tx,
            scope,
            era,
            &move_entry(&intent, character, Status::Declined, Some(reason), None),
            now,
        )?,
        Ok(changes) => {
            let spec = bag
                .contents
                .stack(input.from())
                .map(|st| st.spec)
                .ok_or_else(|| Fault::Integrity("planned move lost its source".into()))?;
            bag.contents
                .after(&changes, spec)
                .map_err(|c| Fault::Integrity(format!("planned move: {}", c.0)))?;
            write_changes(&tx, bag.id, &changes)?;
            let version = advance(&tx, bag.id, bag.version)?;
            let mut result = serde_json::json!({
                "version": version.to_string(),
                "slots": slots_json(&changes),
            });
            with_instance(&tx, &mut result, input.instance())?;
            let result = result.to_string();
            let row = record(
                &tx,
                scope,
                era,
                &move_entry(&intent, character, Status::Committed, None, Some(&result)),
                now,
            )?;
            insert_movement(
                &tx,
                &Movement {
                    key_id: row.key_id,
                    item: input.item(),
                    quantity: input.quantity().get(),
                    source: Some(bag.id),
                    destination: Some(bag.id),
                    reason: None,
                    grant_key: None,
                    instances: &moved(&changes),
                },
            )?;
            row
        }
    };
    crate::identity::commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}

/// `inventory.transfer`, `inventory.drop` and `inventory.give`.
pub(crate) use drops::apply as apply_drop;
pub(crate) use give::apply as apply_give;
pub(crate) use transfer::apply as apply_transfer;
