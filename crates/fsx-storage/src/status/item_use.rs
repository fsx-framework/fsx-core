// SPDX-License-Identifier: GPL-3.0-only
//! Durable `inventory.use`.
//!
//! The item's `[items.<id>.use]` names the units removed and each status's
//! change. One transaction removes the units from the slot with one stock
//! movement that has no destination and the reason `item.used`, advances
//! the bag's version once, applies every status change clamped, journals
//! each, and records the receipt and its audit event. An item that is not
//! used up (`consume = 0`) changes no stack and no version; its effects
//! still apply. Inventory and status share the transaction, so a failure
//! anywhere before the commit leaves neither applied.

use super::{
    Change as StatusChange, Value, disabled as status_disabled, journal, load_active, store,
};
use crate::identity::{Entry, SqliteStorage, find, outside_era, receipt, record};
use crate::inventory::{
    Movement, advance, insert_movement, instances, load_bag, moved, with_instance, write_changes,
};
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::{Actor, Scope};
use fsx_domain::status::{MILLI, USE_VERSION, USED, UseItem, adjusted};
use fsx_types::{CharacterId, EraId, ErrorCode, ReceiptReason};

fn use_entry<'a>(
    intent: &'a str,
    character: &'a CharacterId,
    status: Status,
    reason: Option<ReceiptReason>,
    result: Option<&'a str>,
) -> Entry<'a> {
    Entry {
        command: "inventory.use",
        version: USE_VERSION,
        intent: Some(intent),
        status,
        reason,
        result,
        subject: Some(character.as_str()),
    }
}

/// `inventory.use` by the ready character in `scope`.
pub(crate) fn apply_use(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &UseItem,
    now_ms: i64,
) -> Result<Answer, Fault> {
    if !s.modules().inventory {
        return Ok(Err(Refusal::new(
            ErrorCode::Unsupported,
            "inventory is not enabled",
        )));
    }
    let definition = s.item_use(input.item());
    let status_on = s.modules().status;
    let now = now_ms.div_euclid(1000);
    let at = now_ms.max(0);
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
    // An item without a use table can't be used: refused before execution.
    let Some(definition) = definition else {
        return Ok(Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "the item has no use",
        )));
    };
    if !definition.effects().is_empty() && !status_on {
        return Ok(Err(status_disabled()));
    }
    let Actor::Character(character) = &scope.actor else {
        return Err(Fault::Integrity(
            "inventory.use without a character actor".into(),
        ));
    };
    let Some(bag) = load_bag(&tx, character)? else {
        return Err(Fault::Integrity("a ready character has no bag".into()));
    };
    let consume = definition.consume();
    let changes = match input.plan(&bag.contents, bag.version, consume) {
        Ok(changes) => changes,
        Err(reason) => {
            let row = record(
                &tx,
                scope,
                era,
                &use_entry(&intent, character, Status::Declined, Some(reason), None),
                now,
            )?;
            crate::identity::commit(tx)?;
            return Ok(Ok(receipt(&scope.operation, &row)?));
        }
    };
    // A unique stack's instance, reported with its metadata as it was used.
    let instance = bag
        .contents
        .stack(input.slot())
        .and_then(|st| st.instance.clone());
    let mut result = serde_json::json!({});
    with_instance(&tx, &mut result, instance.as_ref())?;
    // The stock side: the slot's change and one version step.
    let version = if changes.is_empty() {
        bag.version
    } else {
        let spec = bag
            .contents
            .stack(input.slot())
            .map(|st| st.spec)
            .ok_or_else(|| Fault::Integrity("planned use lost its slot".into()))?;
        bag.contents
            .after(&changes, spec)
            .map_err(|c| Fault::Integrity(format!("planned use: {}", c.0)))?;
        write_changes(&tx, bag.id, &changes)?;
        advance(&tx, bag.id, bag.version)?
    };
    // Between the two halves: a failure here must leave neither applied.
    // The status side: each effect on the value derived now, clamped.
    let mut applied: Vec<(Value, i64, i64, i64)> = Vec::new();
    for (status, points) in definition.effects() {
        let Some(value) = load_active(&tx, character, status)? else {
            return Err(Fault::Integrity(
                "an item use names a status that is not configured".into(),
            ));
        };
        let delta = points
            .checked_mul(MILLI)
            .ok_or_else(|| Fault::Integrity("an item use effect overflows".into()))?;
        let before = value.at(at);
        let after = adjusted(value.spec, before, delta);
        store(&tx, character, &value, after, at, value.stored.selected)?;
        applied.push((value, delta, before, after));
    }
    let status: serde_json::Map<String, serde_json::Value> = applied
        .iter()
        .map(|(v, _, _, after)| (v.status.as_str().to_owned(), (*after).into()))
        .collect();
    result["itemId"] = input.item().as_str().into();
    result["consumed"] = consume.into();
    result["slot"] = input.slot().get().into();
    result["version"] = version.to_string().into();
    result["status"] = status.into();
    let result = result.to_string();
    let row = record(
        &tx,
        scope,
        era,
        &use_entry(&intent, character, Status::Committed, None, Some(&result)),
        now,
    )?;
    if consume > 0 {
        insert_movement(
            &tx,
            &Movement {
                key_id: row.key_id,
                item: input.item(),
                quantity: consume,
                source: Some(bag.id),
                destination: None,
                reason: Some(USED),
                grant_key: None,
                instances: &moved(&changes),
            },
        )?;
        // A unique item used up ends.
        instances::end(&tx, &moved(&changes), row.key_id)?;
    }
    for (value, delta, before, after) in &applied {
        journal(
            &tx,
            &StatusChange {
                key_id: row.key_id,
                character,
                value,
                delta_milli: *delta,
                before: *before,
                after: *after,
                reason: USED,
                at_ms: at,
            },
        )?;
    }
    crate::identity::commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}
