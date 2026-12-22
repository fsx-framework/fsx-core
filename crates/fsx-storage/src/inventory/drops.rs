// SPDX-License-Identifier: GPL-3.0-only
//! Ground drops (`[inventory.drops]`): `inventory.drop`, expiry and the startup clear.
//!
//! `inventory.drop` opens a drop at version 0 and lands it on 1 with the
//! moved units in its slot 1, in the same transaction as the bag's change,
//! the receipt and one movement from the bag to the drop.
//!
//! Closing a drop that still holds items (it expired, or startup cleared
//! it) is its own durable operation: one transaction that empties every
//! stack, steps the version once, closes the drop and records one removal
//! movement per stack (no destination, reason `drop.expired` or
//! `drop.cleared`) under an operation key of its own, with a committed
//! receipt and audit events. The key follows the merchant-grant pattern of
//! `shop::stock`: actor kind `account` with the reserved actor `drop:<id>`
//! (a colon is never part of an account ID, so no gameplay scope or lookup
//! can name it) and the reserved operator resource. Its operation ID is a
//! digest of the drop in the open era, so a drop closes at most once and a
//! close interrupted before commit simply runs again.

use super::containers::{Held, close_drop_row, drop_held, event};
use super::issue::OPERATOR;
use super::{
    Movement, advance, insert_movement, instances, load_bag, moved, slots_json, with_instance,
    write_changes,
};
use crate::cached::Cached;
use crate::identity::{
    Entry, Key, SqliteStorage, commit, expect_one, find, find_key, integrity, outside_era, receipt,
    record, record_key,
};
use fsx_core::containers::{ContainerEvent, ContainerKey};
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::{Actor, Scope};
use fsx_domain::containers::{
    CLOSE_VERSION, CloseDrop, CloseReason, DROP_VERSION, DropId, DropStack,
};
use fsx_types::{EraId, ErrorCode, OperationId};
use rusqlite::{Connection, params};

fn unsupported() -> Refusal {
    Refusal::new(
        ErrorCode::Unsupported,
        "ground drops are not configured ([inventory.drops])",
    )
}

/// The reserved operation-key actor of a drop's closing.
pub fn actor(drop: &DropId) -> String {
    format!("drop:{}", drop.as_str())
}

/// The closing's operation ID in `era`: SHA-256 over the drop.
pub fn close_operation(era: &EraId, drop: &DropId) -> Result<OperationId, Fault> {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for part in ["fsx-drop-close", drop.as_str()] {
        ctx.update(&(part.len() as u64).to_be_bytes());
        ctx.update(part.as_bytes());
    }
    let hex: String = ctx
        .finish()
        .as_ref()
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect();
    OperationId::parse(&format!("op.{}.{hex}", era.as_str()))
        .map_err(|e| Fault::Integrity(format!("drop close operation ID: {e}")))
}

fn drop_entry<'a>(
    intent: &'a str,
    subject: &'a str,
    status: Status,
    reason: Option<fsx_types::ReceiptReason>,
    result: Option<&'a str>,
) -> Entry<'a> {
    Entry {
        command: "inventory.drop",
        version: DROP_VERSION,
        intent: Some(intent),
        status,
        reason,
        result,
        subject: Some(subject),
    }
}

/// Durable `inventory.drop` by the ready character in `scope`, opening
/// `drop` on success.
pub(crate) fn apply(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &DropStack,
    drop: &DropId,
    now: i64,
) -> Result<(Answer, Vec<ContainerEvent>), Fault> {
    if !s.modules().inventory {
        return Ok((
            Err(Refusal::new(
                ErrorCode::Unsupported,
                "inventory is not enabled",
            )),
            Vec::new(),
        ));
    }
    let Some(settings) = s.drops() else {
        return Ok((Err(unsupported()), Vec::new()));
    };
    let intent = input.intent();
    let low = s.low_space();
    let tx = match s.begin()? {
        Ok(tx) => tx,
        Err(r) => return Ok((Err(r), Vec::new())),
    };
    if let Some(row) = find(&tx, scope)? {
        if row.status == "cancelled" || row.intent.as_deref() == Some(intent.as_str()) {
            return Ok((Ok(receipt(&scope.operation, &row)?), Vec::new()));
        }
        return Ok((
            Err(Refusal::new(
                ErrorCode::IdConflict,
                "operation ID reused with different input",
            )),
            Vec::new(),
        ));
    }
    if scope.operation.era() != *era {
        return Ok((Err(outside_era()), Vec::new()));
    }
    if let Some(r) = low {
        return Ok((Err(r), Vec::new()));
    }
    let Actor::Character(character) = &scope.actor else {
        return Err(Fault::Integrity(
            "inventory.drop without a character actor".into(),
        ));
    };
    let bag = load_bag(&tx, character)?
        .ok_or_else(|| Fault::Integrity("a ready character has no bag".into()))?;
    let mut events = Vec::new();
    let row = match input.plan(&bag.contents, bag.version, settings.limits) {
        Err(reason) => record(
            &tx,
            scope,
            era,
            &drop_entry(
                &intent,
                character.as_str(),
                Status::Declined,
                Some(reason),
                None,
            ),
            now,
        )?,
        Ok((taken, placed)) => {
            let spec = bag
                .contents
                .stack(input.from_slot)
                .map(|st| st.spec)
                .ok_or_else(|| Fault::Integrity("planned drop lost its source".into()))?;
            bag.contents
                .after(std::slice::from_ref(&taken), spec)
                .map_err(|c| Fault::Integrity(format!("planned bag: {}", c.0)))?;
            if drop_held(&tx, drop)?.is_some() {
                return Err(Fault::Integrity("a fresh drop ID is already taken".into()));
            }
            let expires = settings.expires_at(now);
            let p = &input.position;
            expect_one(tx.execute_cached(
                "INSERT INTO containers (kind, drop_id, pos_x, pos_y, pos_z, bucket, changed_at, \
                 expires_at, slot_limit, mass_limit_g, opening_version, version, created_at) \
                 VALUES ('drop', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 1, ?6)",
                params![
                    drop.as_str(),
                    p.x.get(),
                    p.y.get(),
                    p.z.get(),
                    input.bucket.get(),
                    now,
                    expires,
                    settings.limits.slot_limit(),
                    settings.limits.mass_limit_g()
                ],
            ))?;
            let drop_id = tx.last_insert_rowid();
            write_changes(&tx, bag.id, std::slice::from_ref(&taken))?;
            write_changes(&tx, drop_id, std::slice::from_ref(&placed))?;
            let bag_version = advance(&tx, bag.id, bag.version)?;
            let mut result = serde_json::json!({
                "dropId": drop.as_str(),
                "version": "1",
                "bagVersion": bag_version.to_string(),
                "expiresAt": expires,
                "itemId": input.item.as_str(),
                "quantity": input.quantity.get(),
                "slots": slots_json(std::slice::from_ref(&taken)),
            });
            with_instance(&tx, &mut result, taken.instance.as_ref())?;
            let result = result.to_string();
            let row = record(
                &tx,
                scope,
                era,
                &drop_entry(
                    &intent,
                    character.as_str(),
                    Status::Committed,
                    None,
                    Some(&result),
                ),
                now,
            )?;
            insert_movement(
                &tx,
                &Movement {
                    key_id: row.key_id,
                    item: &input.item,
                    quantity: input.quantity.get(),
                    source: Some(bag.id),
                    destination: Some(drop_id),
                    reason: None,
                    grant_key: None,
                    instances: &moved(std::slice::from_ref(&taken)),
                },
            )?;
            events.push(ContainerEvent {
                key: ContainerKey::Drop(drop.clone()),
                version: fsx_domain::inventory::ContainerVersion::FIRST,
                closed: false,
                opened: Some((input.position, input.bucket)),
            });
            row
        }
    };
    commit(tx)?;
    Ok((Ok(receipt(&scope.operation, &row)?), events))
}

/// Open drops due at `now`: `only` that one, else up to `limit` in expiry
/// order.
fn due(
    conn: &Connection,
    now: i64,
    only: Option<&DropId>,
    limit: u32,
) -> Result<Vec<DropId>, Fault> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT drop_id FROM containers WHERE kind = 'drop' AND closed_at IS NULL \
             AND expires_at IS NOT NULL AND expires_at <= ?1 AND (?2 IS NULL OR drop_id = ?2) \
             ORDER BY expires_at, drop_id LIMIT ?3",
        )
        .map_err(integrity)?;
    let ids = stmt
        .query_map(params![now, only.map(DropId::as_str), limit], |r| {
            r.get::<_, String>(0)
        })
        .map_err(integrity)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(integrity)?;
    ids.into_iter()
        .map(|id| DropId::parse(&id).map_err(|_| Fault::Integrity("stored drop ID".into())))
        .collect()
}

/// Close drops past their expiry, each in its own transaction. Under the
/// storage reserve nothing is closed: the next run tries again.
pub(crate) fn expire(
    s: &mut SqliteStorage,
    era: &EraId,
    now: i64,
    only: Option<&DropId>,
    limit: u32,
) -> Result<Vec<ContainerEvent>, Fault> {
    if !s.modules().inventory || s.low_space().is_some() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for drop in due(s.connection(), now, only, limit)? {
        out.extend(close(s, era, &drop, CloseReason::Expired, now)?);
    }
    Ok(out)
}

/// Every open drop, for the startup clear.
fn open_drops(conn: &Connection) -> Result<Vec<DropId>, Fault> {
    let mut stmt = conn
        .prepare("SELECT drop_id FROM containers WHERE kind = 'drop' AND closed_at IS NULL ORDER BY drop_id")
        .map_err(integrity)?;
    let ids = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(integrity)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(integrity)?;
    ids.into_iter()
        .map(|id| DropId::parse(&id).map_err(|_| Fault::Integrity("stored drop ID".into())))
        .collect()
}

/// Open drops in the world, for `check` and `status`.
pub fn open_count(conn: &Connection) -> Result<i64, crate::StorageError> {
    conn.query_row_cached(
        "SELECT count(*) FROM containers WHERE kind = 'drop' AND closed_at IS NULL",
        [],
        |r| r.get(0),
    )
    .map_err(|e| crate::StorageError::failed("open drops", e))
}

/// `clear_on_restart`: close every open drop before calls are accepted.
pub(crate) fn clear(s: &mut SqliteStorage, era: &EraId, now: i64) -> Result<usize, Fault> {
    let mut closed = 0;
    for drop in open_drops(s.connection())? {
        closed += usize::from(close(s, era, &drop, CloseReason::Cleared, now)?.is_some());
    }
    Ok(closed)
}

/// Without `clear_on_restart`, open drops keep their last change and take
/// the configured lifetime from it. Returns how many expiries changed.
pub(crate) fn rederive(conn: &Connection, lifetime_minutes: u32, now: i64) -> Result<usize, Fault> {
    let secs = i64::from(lifetime_minutes) * 60;
    let changed = conn
        .execute_cached(
            "UPDATE containers SET expires_at = CASE WHEN ?1 = 0 THEN NULL ELSE changed_at + ?1 END \
             WHERE kind = 'drop' AND closed_at IS NULL \
             AND expires_at IS NOT (CASE WHEN ?1 = 0 THEN NULL ELSE changed_at + ?1 END)",
            [secs],
        )
        .map_err(integrity)?;
    if changed > 0 {
        let subject =
            serde_json::json!({"lifetimeMinutes": lifetime_minutes, "drops": changed}).to_string();
        expect_one(conn.execute_cached(
            "INSERT INTO audit_events (sequence, action, subject, at) \
             VALUES (NULL, 'inventory.drops.lifetime', ?1, ?2)",
            params![subject, now],
        ))?;
    }
    Ok(changed)
}

/// Close one open drop for `reason` in its own transaction: removals,
/// version step, closed state, receipt and audit. Nothing if it closed
/// meanwhile.
fn close(
    s: &mut SqliteStorage,
    era: &EraId,
    drop: &DropId,
    reason: CloseReason,
    now: i64,
) -> Result<Option<ContainerEvent>, Fault> {
    let operation = close_operation(era, drop)?;
    let who = actor(drop);
    let key = Key {
        kind: "account",
        actor: &who,
        resource: OPERATOR,
        operation: operation.as_str(),
    };
    let input = CloseDrop {
        drop: drop.clone(),
        reason,
    };
    let intent = input.intent();
    let tx = match s.begin()? {
        Ok(tx) => tx,
        // Busy: the next run tries again.
        Err(_) => return Ok(None),
    };
    let Some(Held {
        id,
        version,
        contents,
        closed: false,
        ..
    }) = drop_held(&tx, drop)?
    else {
        return Ok(None);
    };
    if find_key(&tx, key)?.is_some() {
        return Err(Fault::Integrity(
            "an open drop already has a closing receipt".into(),
        ));
    }
    let plan = CloseDrop::plan(&contents);
    if plan.is_empty() {
        // An open drop is never empty; close it without a movement.
        close_drop_row(&tx, id, drop, reason.stored(), None, now)?;
        commit(tx)?;
        return Ok(Some(event(ContainerKey::Drop(drop.clone()), version, true)));
    }
    write_changes(&tx, id, &plan)?;
    let next = advance(&tx, id, version)?;
    let removed = slots_json(&plan);
    let result = serde_json::json!({
        "dropId": drop.as_str(),
        "reason": reason.movement(),
        "version": next.to_string(),
        "removed": removed,
    })
    .to_string();
    let row = record_key(
        &tx,
        key,
        era,
        &Entry {
            command: "inventory.drop.close",
            version: CLOSE_VERSION,
            intent: Some(&intent),
            status: Status::Committed,
            reason: None,
            result: Some(&result),
            subject: Some(drop.as_str()),
        },
        now,
    )?;
    for c in &plan {
        insert_movement(
            &tx,
            &Movement {
                key_id: row.key_id,
                item: &c.item,
                quantity: c.before,
                source: Some(id),
                destination: None,
                reason: Some(reason.movement()),
                grant_key: None,
                instances: &moved(std::slice::from_ref(c)),
            },
        )?;
    }
    // Unique items the closing removed end with it.
    instances::end(&tx, &moved(&plan), row.key_id)?;
    close_drop_row(&tx, id, drop, reason.stored(), Some(row.sequence), now)?;
    commit(tx)?;
    Ok(Some(event(ContainerKey::Drop(drop.clone()), next, true)))
}
