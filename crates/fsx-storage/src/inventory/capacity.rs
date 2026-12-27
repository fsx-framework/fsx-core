// SPDX-License-Identifier: GPL-3.0-only
//! Durable `inventory.takeItem` and `inventory.setBagLimit`, by the receipt
//! algorithm of `identity.rs`.
//!
//! A take by item removes units of one item from a character's bag across
//! slots in ascending order, in one transaction: one movement without a
//! destination with the reason `take:<reason>`, like `inventory.take`, and
//! the end of every instance it removes. With a metadata match, only
//! instances whose metadata holds every key of it count. A bag limit
//! change writes the bag's new limits, steps its version and journals the
//! change; the schema refuses limits below what the bag holds.

use super::grants::{Begun, active, begin};
use super::{
    Bag, Movement, advance, insert_movement, instances, item_spec, load_bag, moved, slots_json,
};
use crate::cached::Cached;
use crate::identity::{Entry, SqliteStorage, commit, expect_one, receipt, record};
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::Scope;
use fsx_domain::inventory::{Contents, ItemId};
use fsx_domain::items::{ItemInstanceId, Metadata};
use fsx_domain::items_ext::{BAG_LIMIT_VERSION, SetBagLimit, TAKE_ITEM_VERSION, TakeItem, matches};
use fsx_types::{CharacterId, EraId, ErrorCode, ReceiptReason};
use rusqlite::{Connection, params};
use std::collections::BTreeSet;

fn disabled() -> Refusal {
    Refusal::new(ErrorCode::Unsupported, "inventory is not enabled")
}

fn entry<'a>(
    command: &'a str,
    version: &'a str,
    intent: &'a str,
    subject: &'a str,
    status: Status,
    reason: Option<ReceiptReason>,
    result: Option<&'a str>,
) -> Entry<'a> {
    Entry {
        command,
        version,
        intent: Some(intent),
        status,
        reason,
        result,
        subject: Some(subject),
    }
}

/// The target's bag, or `None` when it is not an active character.
fn target_bag(conn: &Connection, target: &CharacterId) -> Result<Option<Bag>, Fault> {
    if !active(conn, target)? {
        return Ok(None);
    }
    load_bag(conn, target)?
        .map(Some)
        .ok_or_else(|| Fault::Integrity("an active character has no bag".into()))
}

/// The instances of `item` in `contents` that the metadata match `pattern`
/// admits; none without a pattern.
pub(super) fn matching(
    conn: &Connection,
    contents: &Contents,
    item: &ItemId,
    pattern: Option<&Metadata>,
) -> Result<BTreeSet<ItemInstanceId>, Fault> {
    let mut out = BTreeSet::new();
    let Some(pattern) = pattern else {
        return Ok(out);
    };
    for st in contents.stacks().iter().filter(|st| st.item == *item) {
        if let Some(i) = &st.instance
            && matches(pattern, &instances::metadata(conn, i)?)
        {
            out.insert(i.clone());
        }
    }
    Ok(out)
}

/// Durable `inventory.takeItem`.
pub(crate) fn apply_take_item(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &TakeItem,
    now: i64,
) -> Result<Answer, Fault> {
    if !s.modules().inventory {
        return Ok(Err(disabled()));
    }
    let intent = input.intent();
    let (tx, actor) = match begin(s, scope, era, &intent, "inventory.takeItem")? {
        Begun::Go { tx, actor } => (tx, actor),
        Begun::Done(a) => return Ok(a),
    };
    let Some(spec) = item_spec(&tx, &input.item)? else {
        return Ok(Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "unknown item",
        )));
    };
    if input.metadata.is_some() && !spec.is_unique() {
        return Ok(Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "a metadata match needs a unique item",
        )));
    }
    let target = input.character.clone().unwrap_or(actor);
    let entry = |status, reason, result| {
        entry(
            "inventory.takeItem",
            TAKE_ITEM_VERSION,
            &intent,
            target.as_str(),
            status,
            reason,
            result,
        )
    };
    let row = match target_bag(&tx, &target)? {
        None => record(
            &tx,
            scope,
            era,
            &entry(
                Status::Declined,
                Some(ReceiptReason::RecipientUnavailable),
                None,
            ),
            now,
        )?,
        Some(bag) => {
            let pattern = input.metadata.as_ref();
            let matching = matching(&tx, &bag.contents, &input.item, pattern)?;
            let planned = input.plan(&bag.contents, |st| {
                input.metadata.is_none()
                    || st.instance.as_ref().is_some_and(|i| matching.contains(i))
            });
            match planned {
                Err(reason) => record(
                    &tx,
                    scope,
                    era,
                    &entry(Status::Declined, Some(reason), None),
                    now,
                )?,
                Ok(changes) => {
                    bag.contents
                        .after(&changes, spec)
                        .map_err(|c| Fault::Integrity(format!("planned take: {}", c.0)))?;
                    super::write_changes(&tx, bag.id, &changes)?;
                    let version = advance(&tx, bag.id, bag.version)?;
                    let ended = moved(&changes);
                    let mut result = serde_json::json!({
                        "characterId": target.as_str(),
                        "itemId": input.item.as_str(),
                        "quantity": input.quantity.get(),
                        "reason": input.reason.as_str(),
                        "version": version.to_string(),
                        "slots": slots_json(&changes),
                    });
                    if !ended.is_empty() {
                        result["instanceIds"] =
                            ended.iter().map(|i| i.as_str()).collect::<Vec<_>>().into();
                    }
                    let text = result.to_string();
                    let row = record(
                        &tx,
                        scope,
                        era,
                        &entry(Status::Committed, None, Some(&text)),
                        now,
                    )?;
                    let reason = format!("take:{}", input.reason.as_str());
                    insert_movement(
                        &tx,
                        &Movement {
                            key_id: row.key_id,
                            item: &input.item,
                            quantity: input.quantity.get(),
                            source: Some(bag.id),
                            destination: None,
                            reason: Some(&reason),
                            grant_key: None,
                            instances: &ended,
                        },
                    )?;
                    instances::end(&tx, &ended, row.key_id)?;
                    row
                }
            }
        }
    };
    commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}

/// Durable `inventory.setBagLimit`.
pub(crate) fn apply_bag_limit(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &SetBagLimit,
    now: i64,
) -> Result<Answer, Fault> {
    if !s.modules().inventory {
        return Ok(Err(disabled()));
    }
    let intent = input.intent();
    let (tx, actor) = match begin(s, scope, era, &intent, "inventory.setBagLimit")? {
        Begun::Go { tx, actor } => (tx, actor),
        Begun::Done(a) => return Ok(a),
    };
    let target = input.character.clone().unwrap_or(actor);
    let entry = |status, reason, result| {
        entry(
            "inventory.setBagLimit",
            BAG_LIMIT_VERSION,
            &intent,
            target.as_str(),
            status,
            reason,
            result,
        )
    };
    let planned = match target_bag(&tx, &target)? {
        None => Err(ReceiptReason::RecipientUnavailable),
        Some(bag) => input.plan(&bag.contents, bag.version).map(|v| (bag, v)),
    };
    let row = match planned {
        Err(reason) => record(
            &tx,
            scope,
            era,
            &entry(Status::Declined, Some(reason), None),
            now,
        )?,
        Ok((bag, _)) => {
            let (slots, mass) = (input.limits.slot_limit(), input.limits.mass_limit_g());
            expect_one(tx.execute_cached(
                "UPDATE containers SET slot_limit = ?1, mass_limit_g = ?2 WHERE container_id = ?3",
                params![slots, mass, bag.id],
            ))?;
            let version = advance(&tx, bag.id, bag.version)?;
            let result = serde_json::json!({
                "characterId": target.as_str(),
                "slotLimit": slots,
                "massLimitG": mass,
                "version": version.to_string(),
            })
            .to_string();
            let row = record(
                &tx,
                scope,
                era,
                &entry(Status::Committed, None, Some(&result)),
                now,
            )?;
            expect_one(tx.execute_cached(
                "INSERT INTO bag_limit_changes (key_id, character_id, slot_limit, mass_limit_g, at) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![row.key_id, target.as_str(), slots, mass, now],
            ))?;
            row
        }
    };
    commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}

/// Independent checks for `fsx-server reconcile`.
pub(crate) const CHECKS: &[(&str, &str)] = &[
    (
        // A take by item removes from the bag its intent names with one
        // movement without a destination.
        "takeItemsMatchTheirMovements",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         JOIN operation_keys k ON k.key_id = r.key_id \
         WHERE r.command = 'inventory.takeItem' AND r.status = 'committed' AND ( \
           k.actor_kind <> 'character' \
           OR (SELECT count(*) FROM stock_movements m WHERE m.key_id = r.key_id) <> 1 \
           OR NOT EXISTS (SELECT 1 FROM stock_movements m \
             JOIN containers s ON s.container_id = m.source_id \
             WHERE m.key_id = r.key_id AND m.destination_id IS NULL AND m.grant_key IS NULL \
             AND s.kind = 'bag' AND m.reason GLOB 'take:?*' \
             AND (r.pruned_at IS NOT NULL OR ( \
               s.character_id = coalesce(json_extract(r.intent, '$[2]'), k.actor_id) \
               AND m.item_id = json_extract(r.intent, '$[3]') \
               AND m.quantity = json_extract(r.intent, '$[4]') \
               AND m.reason = 'take:' || json_extract(r.intent, '$[5]'))))) \
         ORDER BY r.sequence",
    ),
    (
        // Each committed bag limit change has its journal row, and each
        // bag's limits are those of its latest change, if any.
        "bagLimitsMatchTheirJournal",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         WHERE r.command = 'inventory.setBagLimit' AND r.status = 'committed' \
         AND (SELECT count(*) FROM bag_limit_changes b WHERE b.key_id = r.key_id) <> 1 \
         UNION ALL SELECT c.character_id FROM containers c \
         JOIN bag_limit_changes b ON b.character_id = c.character_id \
         WHERE c.kind = 'bag' AND b.change_id = (SELECT max(change_id) FROM bag_limit_changes \
           WHERE character_id = c.character_id) \
         AND (b.slot_limit <> c.slot_limit OR b.mass_limit_g <> c.mass_limit_g)",
    ),
];
