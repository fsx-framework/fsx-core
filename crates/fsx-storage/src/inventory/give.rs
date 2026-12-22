// SPDX-License-Identifier: GPL-3.0-only
//! Durable `inventory.give`: units from the actor's bag to another
//! character's bag, by the receipt algorithm of `identity.rs`. The executor
//! tells whether the recipient is selected in a live session; one who is not,
//! or who does not exist, is `RECIPIENT_UNAVAILABLE`. Giving to oneself is
//! invalid input. A commit writes both bags, steps both versions once and
//! records one movement from the giver's bag to the recipient's, with the
//! receipt.

use super::{
    Movement, advance, insert_movement, load_bag, moved, slots_json, with_instance, write_changes,
};
use crate::identity::{Entry, SqliteStorage, commit, find, outside_era, receipt, record};
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::{Actor, Scope};
use fsx_domain::containers::{GIVE_VERSION, GiveStack};
use fsx_types::{EraId, ErrorCode};

fn entry<'a>(
    intent: &'a str,
    subject: &'a str,
    status: Status,
    reason: Option<fsx_types::ReceiptReason>,
    result: Option<&'a str>,
) -> Entry<'a> {
    Entry {
        command: "inventory.give",
        version: GIVE_VERSION,
        intent: Some(intent),
        status,
        reason,
        result,
        subject: Some(subject),
    }
}

/// Durable `inventory.give` by the ready character in `scope`.
pub(crate) fn apply(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &GiveStack,
    live: bool,
    now: i64,
) -> Result<Answer, Fault> {
    if !s.modules().inventory {
        return Ok(Err(Refusal::new(
            ErrorCode::Unsupported,
            "inventory is not enabled",
        )));
    }
    let intent = input.intent();
    let low = s.low_space();
    let tx = match s.begin()? {
        Ok(tx) => tx,
        Err(r) => return Ok(Err(r)),
    };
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
    let Actor::Character(giver) = &scope.actor else {
        return Err(Fault::Integrity(
            "inventory.give without a character actor".into(),
        ));
    };
    if input.check_giver(giver).is_err() {
        return Ok(Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "a character cannot give to itself",
        )));
    }
    let bag = load_bag(&tx, giver)?
        .ok_or_else(|| Fault::Integrity("a ready character has no bag".into()))?;
    // A live selected character always has its bag.
    let recipient = if live {
        Some(
            load_bag(&tx, &input.to)?
                .ok_or_else(|| Fault::Integrity("a selected recipient has no bag".into()))?,
        )
    } else {
        None
    };
    let plan = input.plan(
        &bag.contents,
        bag.version,
        recipient.as_ref().map(|r| &r.contents),
    );
    let row = match (plan, recipient) {
        (Err(reason), _) => record(
            &tx,
            scope,
            era,
            &entry(
                &intent,
                input.to.as_str(),
                Status::Declined,
                Some(reason),
                None,
            ),
            now,
        )?,
        (Ok((taken, placed)), Some(to)) => {
            let spec = bag
                .contents
                .stack(input.from_slot)
                .map(|st| st.spec)
                .ok_or_else(|| Fault::Integrity("planned give lost its source".into()))?;
            bag.contents
                .after(std::slice::from_ref(&taken), spec)
                .map_err(|c| Fault::Integrity(format!("planned giver: {}", c.0)))?;
            to.contents
                .after(&placed, spec)
                .map_err(|c| Fault::Integrity(format!("planned recipient: {}", c.0)))?;
            if to.id == bag.id {
                return Err(Fault::Integrity("giver and recipient share a bag".into()));
            }
            write_changes(&tx, bag.id, std::slice::from_ref(&taken))?;
            write_changes(&tx, to.id, &placed)?;
            let version = advance(&tx, bag.id, bag.version)?;
            advance(&tx, to.id, to.version)?;
            let mut result = serde_json::json!({
                "itemId": input.item.as_str(),
                "quantity": input.quantity.get(),
                "toCharacterId": input.to.as_str(),
                "version": version.to_string(),
                "slots": slots_json(std::slice::from_ref(&taken)),
            });
            with_instance(&tx, &mut result, taken.instance.as_ref())?;
            let result = result.to_string();
            let row = record(
                &tx,
                scope,
                era,
                &entry(
                    &intent,
                    input.to.as_str(),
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
                    destination: Some(to.id),
                    reason: None,
                    grant_key: None,
                    instances: &moved(std::slice::from_ref(&taken)),
                },
            )?;
            row
        }
        (Ok(_), None) => {
            return Err(Fault::Integrity("a give plan without its recipient".into()));
        }
    };
    commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}
