// SPDX-License-Identifier: GPL-3.0-only
//! Durable `inventory.grant`, `inventory.take` and `inventory.setMetadata`, by the receipt algorithm of `identity.rs`:
//! receipt lookup first, era check, then the domain plan against rows read
//! inside the transaction.
//!
//! A grant issues into a character's bag (the actor's by default), filled
//! as purchases are, under the resource's hourly budget for the item: the
//! committed grants of the last hour are its `grant_spends` rows, so the
//! budget survives a restart. A unique item mints one instance per unit,
//! derived from the operation's scoped key, each with the grant's metadata.
//! One movement without a source records it with the reason
//! `grant:<reason>`; a take is one movement without a destination with the
//! reason `take:<reason>` and ends the instances it removes. The colon
//! never appears in a configured or wire reason, so these movements cannot
//! be confused with issuance, item use or a drop's closing. A metadata
//! change replaces the instance's metadata, journals it in
//! `instance_changes` and steps the bag's version once.

use super::{
    Bag, Movement, advance, insert_movement, instances, item_spec, load_bag, moved, slots_json,
    with_instance, write_changes,
};
use crate::cached::Cached;
use crate::identity::{
    Entry, SqliteStorage, commit, expect_one, find, integrity, outside_era, receipt, record,
};
use crate::tx::Transaction;
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::{Actor, Scope};
use fsx_domain::inventory::ItemSpec;
use fsx_domain::items::{
    GRANT_VERSION, GrantItems, MAX_UNIQUE_GRANT, METADATA_VERSION, Metadata, SetMetadata,
    TAKE_VERSION, TakeItems,
};
use fsx_types::{CharacterId, EraId, ErrorCode, ReceiptReason};
use rusqlite::{Connection, params};

/// The budget window: one hour, in seconds.
pub(crate) const WINDOW_SECS: i64 = 3600;

/// A durable command's opening: either its transaction with the actor, or
/// an answer already settled (a stored receipt or a refusal).
pub(crate) enum Begun<'a> {
    Go {
        tx: Transaction<'a>,
        actor: CharacterId,
    },
    Done(Answer),
}

/// The receipt algorithm's opening steps for a character-scoped command:
/// receipt lookup (a cancelled key stays cancelled, an identical tuple
/// returns the stored outcome, a different tuple is `ID_CONFLICT`), the era
/// check and the storage reserve.
pub(crate) fn begin<'a>(
    s: &'a mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    intent: &str,
    command: &str,
) -> Result<Begun<'a>, Fault> {
    let low = s.low_space();
    let tx = match s.begin()? {
        Ok(tx) => tx,
        Err(r) => return Ok(Begun::Done(Err(r))),
    };
    if let Some(row) = find(&tx, scope)? {
        if row.status == "cancelled" || row.intent.as_deref() == Some(intent) {
            return Ok(Begun::Done(Ok(receipt(&scope.operation, &row)?)));
        }
        return Ok(Begun::Done(Err(Refusal::new(
            ErrorCode::IdConflict,
            "operation ID reused with different input",
        ))));
    }
    if scope.operation.era() != *era {
        return Ok(Begun::Done(Err(outside_era())));
    }
    if let Some(r) = low {
        return Ok(Begun::Done(Err(r)));
    }
    let Actor::Character(actor) = &scope.actor else {
        return Err(Fault::Integrity(format!(
            "{command} without a character actor"
        )));
    };
    Ok(Begun::Go {
        tx,
        actor: actor.clone(),
    })
}

/// Whether `character` exists and is active.
pub(crate) fn active(conn: &Connection, character: &CharacterId) -> Result<bool, Fault> {
    conn.query_row_cached(
        "SELECT EXISTS (SELECT 1 FROM characters WHERE character_id = ?1 AND status = 'active')",
        [character.as_str()],
        |r| r.get(0),
    )
    .map_err(integrity)
}

/// What `resource` spent of its `budget` kind for `subject` in the hour
/// before `now`.
pub(crate) fn spent(
    conn: &Connection,
    resource: &str,
    budget: &str,
    subject: &str,
    now: i64,
) -> Result<u64, Fault> {
    let n: i64 = conn
        .query_row_cached(
            "SELECT coalesce(sum(quantity), 0) FROM grant_spends \
             WHERE resource = ?1 AND budget = ?2 AND subject = ?3 AND at > ?4",
            params![resource, budget, subject, now - WINDOW_SECS],
            |r| r.get(0),
        )
        .map_err(integrity)?;
    u64::try_from(n).map_err(|_| Fault::Integrity("a negative grant spend".into()))
}

/// What `resource` spent of its item budgets in the hour before `now`, for
/// every item it granted.
pub(crate) fn spent_items(
    conn: &Connection,
    resource: &fsx_types::ResourceName,
    now: i64,
) -> Result<std::collections::BTreeMap<String, u64>, Fault> {
    let mut rows = conn
        .prepare_cached(
            "SELECT subject, sum(quantity) FROM grant_spends \
             WHERE resource = ?1 AND budget = 'grant_items' AND at > ?2 GROUP BY subject",
        )
        .map_err(integrity)?;
    rows.query_map(params![resource.as_str(), now - WINDOW_SECS], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })
    .map_err(integrity)?
    .map(|row| {
        let (item, n) = row.map_err(integrity)?;
        let n = u64::try_from(n).map_err(|_| Fault::Integrity("a negative grant spend".into()))?;
        Ok((item, n))
    })
    .collect()
}

/// What is left of `resource`'s hourly `budget` for granting `item`.
pub(crate) fn left(
    conn: &Connection,
    resource: &fsx_types::ResourceName,
    item: &fsx_domain::inventory::ItemId,
    budget: u32,
    now: i64,
) -> Result<u32, Fault> {
    let used = spent(conn, resource.as_str(), "grant_items", item.as_str(), now)?;
    Ok(budget.saturating_sub(u32::try_from(used).unwrap_or(u32::MAX)))
}

/// Record what a committed grant or registration spent.
pub(crate) fn spend(
    tx: &Transaction<'_>,
    key_id: i64,
    resource: &str,
    budget: &str,
    subject: &str,
    quantity: u32,
    now: i64,
) -> Result<(), Fault> {
    expect_one(tx.execute_cached(
        "INSERT INTO grant_spends (key_id, resource, budget, subject, quantity, at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![key_id, resource, budget, subject, quantity, now],
    ))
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

pub(super) fn disabled() -> Refusal {
    Refusal::new(ErrorCode::Unsupported, "inventory is not enabled")
}

pub(super) fn unknown_item() -> Refusal {
    Refusal::new(ErrorCode::InvalidArgument, "unknown item")
}

/// The spec of a grant's item, or why the grant is refused before it is
/// decided: an unknown item, metadata on a fungible one, or more than
/// [`MAX_UNIQUE_GRANT`] units of a unique one.
pub(super) fn grantable(
    conn: &Connection,
    input: &GrantItems,
) -> Result<Result<ItemSpec, Refusal>, Fault> {
    let refused = |message| Ok(Err(Refusal::new(ErrorCode::InvalidArgument, message)));
    let Some(spec) = item_spec(conn, &input.item)? else {
        return Ok(Err(unknown_item()));
    };
    if !spec.is_unique() && input.metadata.is_some() {
        return refused("metadata is for unique items only");
    }
    if spec.is_unique() && input.quantity.get() > MAX_UNIQUE_GRANT {
        return refused("a grant of a unique item is at most 16 units");
    }
    Ok(Ok(spec))
}

/// The target's bag, or `None` when the target is not an active character.
fn target_bag(conn: &Connection, target: &CharacterId) -> Result<Option<Bag>, Fault> {
    if !active(conn, target)? {
        return Ok(None);
    }
    load_bag(conn, target)?
        .map(Some)
        .ok_or_else(|| Fault::Integrity("an active character has no bag".into()))
}

/// Durable `inventory.grant` under the resource's hourly `budget` for the
/// item.
pub(crate) fn apply_grant(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &GrantItems,
    budget: u32,
    now: i64,
) -> Result<Answer, Fault> {
    if !s.modules().inventory {
        return Ok(Err(disabled()));
    }
    let intent = input.intent();
    let (tx, actor) = match begin(s, scope, era, &intent, "inventory.grant")? {
        Begun::Go { tx, actor } => (tx, actor),
        Begun::Done(a) => return Ok(a),
    };
    let spec = match grantable(&tx, input)? {
        Ok(spec) => spec,
        Err(r) => return Ok(Err(r)),
    };
    let quantity = input.quantity.get();
    let target = input.character.clone().unwrap_or_else(|| actor.clone());
    let declined = |tx: &Transaction<'_>, reason| {
        record(
            tx,
            scope,
            era,
            &entry(
                "inventory.grant",
                GRANT_VERSION,
                &intent,
                target.as_str(),
                Status::Declined,
                Some(reason),
                None,
            ),
            now,
        )
    };
    let resource = scope.resource.as_str();
    let left = u64::from(budget).saturating_sub(spent(
        &tx,
        resource,
        "grant_items",
        input.item.as_str(),
        now,
    )?);
    let minted = if spec.is_unique() {
        let seed = instances::seed(
            scope.actor.kind(),
            scope.actor.id(),
            resource,
            scope.operation.as_str(),
        );
        instances::mint_all(&seed, quantity)
    } else {
        Vec::new()
    };
    let row = match target_bag(&tx, &target)? {
        None => declined(&tx, ReceiptReason::RecipientUnavailable)?,
        Some(bag) => match input.plan(&bag.contents, spec, left, &minted) {
            Err(reason) => declined(&tx, reason)?,
            Ok(changes) => {
                bag.contents
                    .after(&changes, spec)
                    .map_err(|c| Fault::Integrity(format!("planned grant: {}", c.0)))?;
                let version = bag
                    .version
                    .next()
                    .ok_or_else(|| Fault::Integrity("container version overflow".into()))?;
                let metadata = input.metadata.clone().unwrap_or_else(Metadata::empty);
                let mut result = serde_json::json!({
                    "characterId": target.as_str(),
                    "itemId": input.item.as_str(),
                    "quantity": quantity,
                    "version": version.to_string(),
                });
                if spec.is_unique() {
                    result["instanceIds"] =
                        minted.iter().map(|i| i.as_str()).collect::<Vec<_>>().into();
                    result["metadata"] = metadata.value().clone();
                }
                let text = result.to_string();
                let row = record(
                    &tx,
                    scope,
                    era,
                    &entry(
                        "inventory.grant",
                        GRANT_VERSION,
                        &intent,
                        target.as_str(),
                        Status::Committed,
                        None,
                        Some(&text),
                    ),
                    now,
                )?;
                instances::create(&tx, &minted, &input.item, &metadata, row.key_id)?;
                write_changes(&tx, bag.id, &changes)?;
                advance(&tx, bag.id, bag.version)?;
                let reason = format!("grant:{}", input.reason.as_str());
                insert_movement(
                    &tx,
                    &Movement {
                        key_id: row.key_id,
                        item: &input.item,
                        quantity,
                        source: None,
                        destination: Some(bag.id),
                        reason: Some(&reason),
                        grant_key: None,
                        instances: &minted,
                    },
                )?;
                spend(
                    &tx,
                    row.key_id,
                    resource,
                    "grant_items",
                    input.item.as_str(),
                    quantity,
                    now,
                )?;
                row
            }
        },
    };
    commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}

/// Durable `inventory.take`: units out of one slot of a character's bag.
pub(crate) fn apply_take(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &TakeItems,
    now: i64,
) -> Result<Answer, Fault> {
    if !s.modules().inventory {
        return Ok(Err(disabled()));
    }
    let intent = input.intent();
    let (tx, actor) = match begin(s, scope, era, &intent, "inventory.take")? {
        Begun::Go { tx, actor } => (tx, actor),
        Begun::Done(a) => return Ok(a),
    };
    if item_spec(&tx, &input.item)?.is_none() {
        return Ok(Err(unknown_item()));
    }
    let target = input.character.clone().unwrap_or(actor);
    let entry = |status, reason, result| {
        entry(
            "inventory.take",
            TAKE_VERSION,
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
        Some(bag) => match input.plan(&bag.contents, bag.version) {
            Err(reason) => record(
                &tx,
                scope,
                era,
                &entry(Status::Declined, Some(reason), None),
                now,
            )?,
            Ok(change) => {
                let spec = bag
                    .contents
                    .stack(input.slot)
                    .map(|st| st.spec)
                    .ok_or_else(|| Fault::Integrity("planned take lost its slot".into()))?;
                let changes = [change];
                bag.contents
                    .after(&changes, spec)
                    .map_err(|c| Fault::Integrity(format!("planned take: {}", c.0)))?;
                write_changes(&tx, bag.id, &changes)?;
                let version = advance(&tx, bag.id, bag.version)?;
                let mut result = serde_json::json!({
                    "characterId": target.as_str(),
                    "itemId": input.item.as_str(),
                    "quantity": input.quantity.get(),
                    "reason": input.reason.as_str(),
                    "version": version.to_string(),
                    "slots": slots_json(&changes),
                });
                with_instance(&tx, &mut result, changes[0].instance.as_ref())?;
                let text = result.to_string();
                let row = record(
                    &tx,
                    scope,
                    era,
                    &entry(Status::Committed, None, Some(&text)),
                    now,
                )?;
                let reason = format!("take:{}", input.reason.as_str());
                let ended = moved(&changes);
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
        },
    };
    commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}

/// Durable `inventory.setMetadata`: replace a unique instance's metadata.
pub(crate) fn apply_set_metadata(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &SetMetadata,
    now: i64,
) -> Result<Answer, Fault> {
    if !s.modules().inventory {
        return Ok(Err(disabled()));
    }
    let intent = input.intent();
    let (tx, actor) = match begin(s, scope, era, &intent, "inventory.setMetadata")? {
        Begun::Go { tx, actor } => (tx, actor),
        Begun::Done(a) => return Ok(a),
    };
    let target = input.character.clone().unwrap_or(actor);
    let entry = |status, reason, result| {
        entry(
            "inventory.setMetadata",
            METADATA_VERSION,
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
        Some(bag) => match input.plan(&bag.contents, bag.version) {
            Err(reason) => record(
                &tx,
                scope,
                era,
                &entry(Status::Declined, Some(reason), None),
                now,
            )?,
            Ok(item) => {
                let version = advance(&tx, bag.id, bag.version)?;
                let result = serde_json::json!({
                    "characterId": target.as_str(),
                    "slot": input.slot.get(),
                    "itemId": item.as_str(),
                    "instanceId": input.instance.as_str(),
                    "metadata": input.metadata.value(),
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
                instances::set(&tx, &input.instance, &input.metadata, bag.id, row.key_id)?;
                row
            }
        },
    };
    commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}
