// SPDX-License-Identifier: GPL-3.0-only
//! Offline, audited stocking of merchants.
//!
//! [`stock`] places units into a merchant's stock container. Its grant key
//! is a digest of the merchant, item and reason, unique in the movement
//! journal for the life of the world: repeating a grant, even under a later
//! era, stocks nothing and answers with the original receipt; the same key
//! with another quantity is refused. A grant is a receipt-backed operation
//! with a committed receipt, an audit event, one version step and one
//! movement without a source.
//!
//! The operation key's actor kind is fixed to `account` or `character` by
//! migration 2, and widening it would rebuild a table the receipts, ledger
//! and movement journal reference. A merchant grant is therefore keyed under
//! the `account` kind with the reserved actor `merchant:<id>` and the
//! operator resource. A colon is never part of a stable account ID, so no
//! account, gameplay scope or lookup can ever name this key; reconcile
//! checks that every such key belongs to the merchant whose stock it filled.
//!
//! [`open_merchant`] issues a merchant's opening balance from the clearing
//! wallet, like `money open` for a character.

use super::load_stock;
use crate::StorageError;
use crate::cached::Cached;
use crate::economy::{Holder, Settings};
use crate::identity::{Entry, Key, find_key, record_key_by};
use crate::inventory::issue::OPERATOR;
use crate::inventory::{Movement, advance, insert_movement, item_spec, slots_json, write_changes};
use crate::tx::Transaction;
use fsx_core::outcome::{Fault, Status};
use fsx_domain::economy::Currency;
use fsx_domain::shop::{MerchantId, STOCK_VERSION, StockGrant};
use fsx_types::{Amount, EraId, OperationId, OperatorName};
use rusqlite::{Connection, OptionalExtension};

/// The reserved operation-key actor of a merchant's operator grants.
pub fn actor(merchant: &MerchantId) -> String {
    format!("merchant:{}", merchant.as_str())
}

/// The outcome of a stock grant.
#[derive(Clone, Debug, PartialEq)]
pub struct Stocked {
    pub operation: OperationId,
    pub sequence: u64,
    /// The stored receipt result: merchant, item, quantity, version, slots.
    pub result: serde_json::Value,
    /// True when this grant had already been stocked: nothing changed now.
    pub duplicate: bool,
}

/// An earlier grant's operation ID, status, intent, result and sequence.
type Earlier = (String, String, Option<String>, Option<String>, i64);

/// SHA-256 over the length-prefixed merchant, item and reason.
pub fn grant_key(grant: &StockGrant) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for part in [
        "fsx-shop-stock",
        grant.merchant.as_str(),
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
) -> Result<Stocked, StorageError> {
    if status != "committed" {
        return Err(refused(
            "this grant key was settled without stocking; choose another reason",
        ));
    }
    let Some(stored_intent) = stored_intent else {
        return Err(refused(
            "this grant was already stocked; its era was pruned, so its receipt is no longer available; nothing was stocked",
        ));
    };
    if stored_intent != intent {
        return Err(refused(
            "this grant was already stocked with a different quantity; nothing was stocked",
        ));
    }
    let result = result
        .and_then(|r| serde_json::from_str(r).ok())
        .ok_or_else(|| StorageError::Failed("stored stock result is invalid".into()))?;
    Ok(Stocked {
        operation,
        sequence: u64::try_from(sequence)
            .map_err(|_| StorageError::Failed("stored sequence is invalid".into()))?,
        result,
        duplicate: true,
    })
}

/// Stock `grant` into its merchant's container under the open `era`, on
/// behalf of `operator`, whom the audit event names. The operator is not
/// part of the grant key. The caller holds the world lock and has synced
/// both catalogs.
pub fn stock(
    conn: &mut Connection,
    era: &EraId,
    grant: &StockGrant,
    operator: &OperatorName,
    now: i64,
) -> Result<Stocked, StorageError> {
    crate::offline::grant(conn, |tx| {
        let done = stock_in(tx, era, grant, operator, now)?;
        let wrote = !done.duplicate;
        Ok((done, wrote))
    })
}

/// [`stock`] inside the caller's transaction, after the catalog sync it
/// depends on. A refusal writes nothing itself; the caller's
/// transaction rolls back whatever came before.
pub fn stock_in(
    tx: &Transaction<'_>,
    era: &EraId,
    grant: &StockGrant,
    operator: &OperatorName,
    now: i64,
) -> Result<Stocked, StorageError> {
    let key = grant_key(grant);
    let operation = OperationId::parse(&format!("op.{}.{}", era.as_str(), &key[..32]))
        .map_err(|e| StorageError::Failed(format!("grant operation ID: {e}")))?;
    let actor = actor(&grant.merchant);
    let scoped = Key {
        kind: "account",
        actor: &actor,
        resource: OPERATOR,
        operation: operation.as_str(),
    };
    let intent = grant.intent();
    let earlier: Option<Earlier> = tx
        .query_row_cached(
            "SELECT k.operation_id, r.status, r.intent, r.result, r.sequence \
             FROM stock_movements m JOIN operation_keys k ON k.key_id = m.key_id \
             JOIN operation_receipts r ON r.key_id = k.key_id WHERE m.grant_key = ?1",
            [&key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .map_err(|e| StorageError::failed("stock", e))?;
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
    if let Some(row) = find_key(tx, scoped).map_err(fault)? {
        return answer(
            operation,
            &intent,
            row.intent.as_deref(),
            &row.status,
            row.result.as_deref(),
            row.sequence,
        );
    }
    let stock = load_stock(tx, &grant.merchant)
        .map_err(fault)?
        .ok_or_else(|| {
            refused(format!(
                "merchant {} has no stock container in this world; configure it and run check",
                grant.merchant
            ))
        })?;
    let spec = item_spec(tx, &grant.item)
        .map_err(fault)?
        .ok_or_else(|| refused(format!("item {} is not defined in this world", grant.item)))?;
    let quantity = grant.quantity();
    if spec.is_unique() {
        return Err(refused(format!(
            "item {} is unique; a merchant cannot stock it",
            grant.item
        )));
    }
    let changes = stock
        .contents
        .place(&grant.item, spec, quantity)
        .map_err(|_| {
            refused("the stock container has no room for this grant; nothing was stocked")
        })?;
    stock
        .contents
        .after(&changes, spec)
        .map_err(|c| StorageError::Failed(format!("planned stock: {}", c.0)))?;
    write_changes(tx, stock.id, &changes).map_err(fault)?;
    let version = advance(tx, stock.id, stock.version).map_err(fault)?;
    let result = serde_json::json!({
        "merchantId": grant.merchant.as_str(),
        "itemId": grant.item.as_str(),
        "quantity": quantity,
        "version": version.to_string(),
        "slots": slots_json(&changes),
    });
    let text = result.to_string();
    let row = record_key_by(
        tx,
        scoped,
        era,
        &Entry {
            command: "shop.stock",
            version: STOCK_VERSION,
            intent: Some(&intent),
            status: Status::Committed,
            reason: None,
            result: Some(&text),
            subject: Some(grant.merchant.as_str()),
        },
        Some(operator),
        now,
    )
    .map_err(fault)?;
    insert_movement(
        tx,
        &Movement {
            key_id: row.key_id,
            item: &grant.item,
            quantity,
            source: None,
            destination: Some(stock.id),
            reason: Some(grant.note.as_str()),
            grant_key: Some(&key),
            instances: &[],
        },
    )
    .map_err(fault)?;
    Ok(Stocked {
        operation,
        sequence: u64::try_from(row.sequence)
            .map_err(|_| StorageError::Failed("sequence is invalid".into()))?,
        result,
        duplicate: false,
    })
}

/// The result of a merchant's opening balance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MerchantOpening {
    pub merchant: MerchantId,
    pub amount: Amount,
    pub currency: Currency,
    pub ledger_id: String,
    pub sequence: i64,
    /// False when this grant already existed with the same amount and reason.
    pub created: bool,
    /// The clearing wallet's balance after the call.
    pub clearing: i64,
}

/// Issue a merchant's opening balance from the clearing wallet, once per
/// merchant and currency. Offline only: the caller holds the world lock
/// and has synced the shop catalog, which opened the merchant's wallet.
pub fn open_merchant(
    conn: &mut Connection,
    settings: &Settings,
    merchant: &MerchantId,
    amount: Amount,
    reason: &str,
    operator: &OperatorName,
    now: i64,
) -> Result<MerchantOpening, StorageError> {
    crate::offline::grant(conn, |tx| {
        let o = open_merchant_in(tx, settings, merchant, amount, reason, operator, now)?;
        let created = o.created;
        Ok((o, created))
    })
}

/// [`open_merchant`] inside the caller's transaction, after the catalog
/// sync that opens the merchant's wallet. A refusal writes nothing itself;
/// the caller's transaction rolls back whatever came before.
pub fn open_merchant_in(
    tx: &Transaction<'_>,
    settings: &Settings,
    merchant: &MerchantId,
    amount: Amount,
    reason: &str,
    operator: &OperatorName,
    now: i64,
) -> Result<MerchantOpening, StorageError> {
    let o = crate::economy::open_for_in(
        tx,
        settings,
        Holder::Merchant(merchant),
        amount,
        reason,
        operator,
        now,
    )?;
    Ok(MerchantOpening {
        merchant: merchant.clone(),
        amount,
        currency: settings.currency,
        ledger_id: o.ledger_id,
        sequence: o.sequence,
        created: o.created,
        clearing: o.clearing,
    })
}
