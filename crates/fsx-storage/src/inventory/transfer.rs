// SPDX-License-Identifier: GPL-3.0-only
//! Durable `inventory.transfer`, by the receipt algorithm of `identity.rs`:
//! receipt lookup first, era check, then the references resolved for the
//! actor (an unknown stash or drop is `INVALID_ARGUMENT`, no receipt), the
//! stash policy and the domain plan against rows read inside the transaction.
//!
//! A commit writes both containers' stacks with guarded statements, steps
//! each changed container's version once (a per-character stash created by
//! its first item opens at 0 and lands on 1), records a drop's change for
//! its expiry, closes a drop the transfer emptied, and records one movement
//! under the operation key with the receipt and its audit event.

use super::containers::{
    Resolved, close_drop_row, event, open_character_stash, open_vehicle_part, resolve, side_json,
    step, touch_drop,
};
use super::{Movement, insert_movement, moved, slots_json, with_instance, write_changes};
use crate::identity::{Entry, SqliteStorage, commit, find, outside_era, receipt, record};
use fsx_core::containers::ContainerEvent;
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::{Actor, Scope};
use fsx_domain::containers::{TRANSFER_VERSION, TransferStack};
use fsx_domain::groups::GroupId;
use fsx_types::{EraId, ErrorCode};

fn disabled() -> Refusal {
    Refusal::new(ErrorCode::Unsupported, "inventory is not enabled")
}

fn entry<'a>(
    intent: &'a str,
    subject: &'a str,
    status: Status,
    reason: Option<fsx_types::ReceiptReason>,
    result: Option<&'a str>,
) -> Entry<'a> {
    Entry {
        command: "inventory.transfer",
        version: TRANSFER_VERSION,
        intent: Some(intent),
        status,
        reason,
        result,
        subject: Some(subject),
    }
}

/// Durable `inventory.transfer` by the ready character in `scope`; `duty`
/// is the group it is on duty for, from the executor's live view.
pub(crate) fn apply(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &TransferStack,
    duty: Option<&GroupId>,
    now: i64,
) -> Result<(Answer, Vec<ContainerEvent>), Fault> {
    if !s.modules().inventory {
        return Ok((Err(disabled()), Vec::new()));
    }
    let settings = s.drops();
    let vehicles = s.vehicles().cloned();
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
            "inventory.transfer without a character actor".into(),
        ));
    };
    let from = match resolve(&tx, character, input.from(), vehicles.as_ref())? {
        Ok(r) => r,
        Err(r) => return Ok((Err(r), Vec::new())),
    };
    let to = if input.inside_one() {
        None
    } else {
        match resolve(&tx, character, input.to(), vehicles.as_ref())? {
            Ok(r) => Some(r),
            Err(r) => return Ok((Err(r), Vec::new())),
        }
    };
    let to_side = to.as_ref().unwrap_or(&from);
    let mut allowed = true;
    for side in [&from, to_side] {
        allowed &= side.admits(&tx, character, duty)?;
    }
    let plan = input.plan(&from.side(now), &to_side.side(now), allowed);
    let mut events = Vec::new();
    let row = match plan {
        Err(reason) => record(
            &tx,
            scope,
            era,
            &entry(
                &intent,
                character.as_str(),
                Status::Declined,
                Some(reason),
                None,
            ),
            now,
        )?,
        Ok(plan) => {
            let spec = from
                .contents()
                .stack(input.from_slot())
                .map(|st| st.spec)
                .ok_or_else(|| Fault::Integrity("planned transfer lost its source".into()))?;
            from.contents()
                .after(&plan.from, spec)
                .map_err(|c| Fault::Integrity(format!("planned source: {}", c.0)))?;
            to_side
                .contents()
                .after(&plan.to, spec)
                .map_err(|c| Fault::Integrity(format!("planned destination: {}", c.0)))?;
            // The destination may be a per-character stash's or a vehicle
            // part's first item.
            let created = match (to_side.held(), to_side) {
                (None, Resolved::Stash { def, .. }) => {
                    Some(open_character_stash(&tx, def, character, now)?)
                }
                (
                    None,
                    Resolved::Vehicle {
                        vehicle,
                        part,
                        empty,
                        ..
                    },
                ) => Some(open_vehicle_part(&tx, vehicle, *part, empty.limits(), now)?),
                _ => None,
            };
            let from_id = from
                .held()
                .map(|h| h.id)
                .ok_or_else(|| Fault::Integrity("a transfer source has no row".into()))?;
            let to_id = to_side
                .held()
                .map(|h| h.id)
                .or(created)
                .ok_or_else(|| Fault::Integrity("a transfer destination has no row".into()))?;
            write_changes(&tx, from_id, &plan.from)?;
            write_changes(&tx, to_id, &plan.to)?;
            let from_version = step(&tx, from.held(), None)?;
            let to_version = if input.inside_one() {
                from_version
            } else {
                step(&tx, to_side.held(), created)?
            };
            for (side, id) in [(&from, from_id), (to_side, to_id)] {
                if matches!(side, Resolved::Drop { .. }) {
                    touch_drop(&tx, id, settings.as_ref(), now)?;
                }
            }
            // A drop the transfer emptied closes in the same transaction.
            let emptied = match &from {
                Resolved::Drop { held, .. } => {
                    let left = held
                        .contents
                        .after(&plan.from, spec)
                        .map_err(|c| Fault::Integrity(format!("planned drop: {}", c.0)))?;
                    left.stacks().is_empty()
                }
                _ => false,
            };
            let mut result = serde_json::json!({
                "itemId": input.item().as_str(),
                "quantity": input.quantity().get(),
                "from": side_json(input.from(), from_version, emptied, slots_json(&plan.from)),
                "to": side_json(input.to(), to_version, false, slots_json(&plan.to)),
            });
            let instance = plan.from.iter().find_map(|c| c.instance.clone());
            with_instance(&tx, &mut result, instance.as_ref())?;
            let result = result.to_string();
            let row = record(
                &tx,
                scope,
                era,
                &entry(
                    &intent,
                    character.as_str(),
                    Status::Committed,
                    None,
                    Some(&result),
                ),
                now,
            )?;
            if let (true, Resolved::Drop { id, .. }) = (emptied, &from) {
                close_drop_row(&tx, from_id, id, "emptied", Some(row.sequence), now)?;
            }
            insert_movement(
                &tx,
                &Movement {
                    key_id: row.key_id,
                    item: input.item(),
                    quantity: input.quantity().get(),
                    source: Some(from_id),
                    destination: Some(to_id),
                    reason: None,
                    grant_key: None,
                    instances: &moved(&plan.from),
                },
            )?;
            if let Some(key) = from.key() {
                events.push(event(key, from_version, emptied));
            }
            if let (Some(key), false) = (to_side.key(), input.inside_one()) {
                events.push(event(key, to_version, false));
            }
            row
        }
    };
    commit(tx)?;
    Ok((Ok(receipt(&scope.operation, &row)?), events))
}
