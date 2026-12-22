// SPDX-License-Identifier: GPL-3.0-only
//! Offline, audited issuance: the only way stock enters a bag outside a
//! business transfer.
//!
//! The grant key is a digest of the character, item and reason. It is unique
//! in the movement journal for the life of the world, so repeating a grant,
//! even under a later operation era, issues nothing and answers with the
//! original receipt; the same key with another quantity is refused. A grant
//! is a receipt-backed operation scoped to the character and the reserved
//! resource [`OPERATOR`], with a committed receipt, an audit event, one
//! version step and one movement. A grant that does not fit is refused
//! without any write, so it can be retried once there is room.

use super::{
    Movement, advance, insert_movement, instances, item_spec, load_bag, slots_json, write_changes,
};
use crate::StorageError;
use crate::cached::Cached;
use crate::identity::{Entry, Key, find, record_key_by};
use crate::tx::Transaction;
use fsx_core::outcome::{Fault, Status};
use fsx_core::storage::{Actor, Scope};
use fsx_domain::inventory::{ISSUE_VERSION, Issue};
use fsx_types::{CharacterId, EraId, OperationId, OperatorName, ResourceName};
use rusqlite::{Connection, OptionalExtension};

/// The resource name that scopes operator grants. Configuration refuses it
/// for a gameplay resource.
pub const OPERATOR: &str = "fsx-operator";

/// The outcome of an issuance.
#[derive(Clone, Debug, PartialEq)]
pub struct Issued {
    pub operation: OperationId,
    pub sequence: u64,
    /// The stored receipt result: item, quantity, new version and slots.
    pub result: serde_json::Value,
    /// True when this grant had already been issued: nothing changed now.
    pub duplicate: bool,
}

/// An earlier grant's operation ID, status, intent, result and sequence.
type Earlier = (String, String, Option<String>, Option<String>, i64);

/// SHA-256 over the length-prefixed character, item and reason.
pub fn grant_key(character: &CharacterId, grant: &Issue) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for part in [
        "fsx-inventory-issue",
        character.as_str(),
        grant.item.as_str(),
        grant.note.as_str(),
    ] {
        ctx.update(&(part.len() as u64).to_be_bytes());
        ctx.update(part.as_bytes());
    }
    ctx.finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn refused(message: impl Into<String>) -> StorageError {
    StorageError::Refused(message.into())
}

fn fault(f: Fault) -> StorageError {
    StorageError::Failed(f.to_string())
}

/// A stored receipt answered for a repeated grant.
fn answer(
    operation: OperationId,
    intent: &str,
    stored_intent: Option<&str>,
    status: &str,
    result: Option<&str>,
    sequence: i64,
) -> Result<Issued, StorageError> {
    if status != "committed" {
        return Err(refused(
            "this grant key was settled without an issuance; choose another reason",
        ));
    }
    let Some(stored_intent) = stored_intent else {
        return Err(refused(
            "this grant was already issued; its era was pruned, so its receipt is no longer available; nothing was issued",
        ));
    };
    if stored_intent != intent {
        return Err(refused(
            "this grant was already issued with a different quantity; nothing was issued",
        ));
    }
    let result = result
        .and_then(|r| serde_json::from_str(r).ok())
        .ok_or_else(|| StorageError::Failed("stored issuance result is invalid".into()))?;
    Ok(Issued {
        operation,
        sequence: u64::try_from(sequence)
            .map_err(|_| StorageError::Failed("stored sequence is invalid".into()))?,
        result,
        duplicate: true,
    })
}

/// Issue `grant` into the bag of `character` under the open `era`, on
/// behalf of `operator`, whom the audit event names. The operator is not
/// part of the grant key: a repeat by anyone answers with the original. The
/// caller holds the world lock and has synced the catalog.
pub fn issue(
    conn: &mut Connection,
    era: &EraId,
    character: &CharacterId,
    grant: &Issue,
    operator: &OperatorName,
    now: i64,
) -> Result<Issued, StorageError> {
    crate::offline::grant(conn, |tx| {
        let done = issue_in(tx, era, character, grant, operator, now)?;
        let wrote = !done.duplicate;
        Ok((done, wrote))
    })
}

/// [`issue`] inside the caller's transaction, after the catalog sync it
/// depends on. A refusal writes nothing itself; the caller's
/// transaction rolls back whatever came before.
pub fn issue_in(
    tx: &Transaction<'_>,
    era: &EraId,
    character: &CharacterId,
    grant: &Issue,
    operator: &OperatorName,
    now: i64,
) -> Result<Issued, StorageError> {
    let key = grant_key(character, grant);
    let operation = OperationId::parse(&format!("op.{}.{}", era.as_str(), &key[..32]))
        .map_err(|e| StorageError::Failed(format!("grant operation ID: {e}")))?;
    let scope = Scope {
        actor: Actor::Character(character.clone()),
        resource: ResourceName::parse(OPERATOR)
            .map_err(|e| StorageError::Failed(format!("operator resource: {e}")))?,
        operation: operation.clone(),
    };
    let intent = grant.intent();
    // The grant key is permanent: an earlier issuance, in any era, answers.
    let earlier: Option<Earlier> = tx
        .query_row_cached(
            "SELECT k.operation_id, r.status, r.intent, r.result, r.sequence \
             FROM stock_movements m JOIN operation_keys k ON k.key_id = m.key_id \
             JOIN operation_receipts r ON r.key_id = k.key_id WHERE m.grant_key = ?1",
            [&key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .map_err(|e| StorageError::failed("issue", e))?;
    if let Some((op, status, stored, result, sequence)) = earlier {
        let op = OperationId::parse(&op)
            .map_err(|_| StorageError::Failed("stored operation ID is invalid".into()))?;
        return answer(
            op,
            &intent,
            stored.as_deref(),
            &status,
            result.as_deref(),
            sequence,
        );
    }
    if let Some(row) = find(tx, &scope).map_err(fault)? {
        return answer(
            operation,
            &intent,
            row.intent.as_deref(),
            &row.status,
            row.result.as_deref(),
            row.sequence,
        );
    }
    let active: bool = tx
        .query_row_cached(
            "SELECT EXISTS (SELECT 1 FROM characters WHERE character_id = ?1 AND status = 'active')",
            [character.as_str()],
            |r| r.get(0),
        )
        .map_err(|e| StorageError::failed("issue", e))?;
    if !active {
        return Err(refused(crate::characters::unknown(character.as_str())));
    }
    let bag = load_bag(tx, character).map_err(fault)?.ok_or_else(|| {
        refused("the character has no bag; enable the inventory module and run check")
    })?;
    let spec = item_spec(tx, &grant.item)
        .map_err(fault)?
        .ok_or_else(|| refused(format!("item {} is not defined in this world", grant.item)))?;
    let quantity = grant.quantity.get();
    // A unique item's units are instances minted from the grant key, each
    // with empty metadata.
    let minted = if spec.is_unique() {
        instances::mint_all(&key, quantity)
    } else {
        Vec::new()
    };
    let changes = if spec.is_unique() {
        bag.contents.place_instances(&grant.item, spec, &minted)
    } else {
        bag.contents.place(&grant.item, spec, quantity)
    }
    .map_err(|_| refused("the bag has no room for this issuance; nothing was issued"))?;
    bag.contents
        .after(&changes, spec)
        .map_err(|c| StorageError::Failed(format!("planned issuance: {}", c.0)))?;
    let version = bag
        .version
        .next()
        .ok_or_else(|| StorageError::Failed("the bag version is exhausted".into()))?;
    let mut result = serde_json::json!({
        "itemId": grant.item.as_str(),
        "quantity": quantity,
        "version": version.to_string(),
        "slots": slots_json(&changes),
    });
    if !minted.is_empty() {
        result["instanceIds"] = minted.iter().map(|i| i.as_str()).collect::<Vec<_>>().into();
    }
    let text = result.to_string();
    let row = record_key_by(
        tx,
        Key::of(&scope),
        era,
        &Entry {
            command: "inventory.issue",
            version: ISSUE_VERSION,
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
    let empty = fsx_domain::items::Metadata::empty();
    instances::create(tx, &minted, &grant.item, &empty, row.key_id).map_err(fault)?;
    write_changes(tx, bag.id, &changes).map_err(fault)?;
    if advance(tx, bag.id, bag.version).map_err(fault)? != version {
        return Err(StorageError::Failed("issuance version step".into()));
    }
    insert_movement(
        tx,
        &Movement {
            key_id: row.key_id,
            item: &grant.item,
            quantity,
            source: None,
            destination: Some(bag.id),
            reason: Some(grant.note.as_str()),
            grant_key: Some(&key),
            instances: &minted,
        },
    )
    .map_err(fault)?;
    Ok(Issued {
        operation,
        sequence: u64::try_from(row.sequence)
            .map_err(|_| StorageError::Failed("sequence is invalid".into()))?,
        result,
        duplicate: false,
    })
}
