// SPDX-License-Identifier: GPL-3.0-only
//! Scoped operation keys and their terminal receipts: lookup by the entire
//! scoped key, sequence allocation and the receipt, key and audit rows every
//! durable command records. Pruned receipts are never returned.

use crate::cached::Cached;
use crate::identity::{expect_one, integrity};
use crate::tx::Transaction;
use fsx_core::outcome::{Fault, Receipt, Refusal, Status};
use fsx_core::storage::Scope;
use fsx_types::{EraId, ErrorCode, OperationId, OperatorName, ReceiptReason, Sequence};
use rusqlite::{Connection, OptionalExtension, params};

/// A stored terminal receipt and its permanent operation key.
pub(crate) struct Row {
    pub(crate) key_id: i64,
    pub(crate) status: String,
    pub(crate) intent: Option<String>,
    pub(crate) reason: Option<String>,
    pub(crate) result: Option<String>,
    pub(crate) sequence: i64,
}

/// Scoped key columns; merchant grants use a reserved actor (`shop::stock`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Key<'a> {
    pub(crate) kind: &'a str,
    pub(crate) actor: &'a str,
    pub(crate) resource: &'a str,
    pub(crate) operation: &'a str,
}

impl<'a> Key<'a> {
    pub(crate) fn of(s: &'a Scope) -> Key<'a> {
        Key {
            kind: s.actor.kind(),
            actor: s.actor.id(),
            resource: s.resource.as_str(),
            operation: s.operation.as_str(),
        }
    }
}

pub(crate) fn find(conn: &Connection, s: &Scope) -> Result<Option<Row>, Fault> {
    find_key(conn, Key::of(s))
}

/// The whole receipt under a scoped key. A pruned receipt has no body and
/// is not returned: only a sealed era can be pruned, so the caller's era
/// check answers `HISTORY_UNAVAILABLE` and nothing executes.
pub(crate) fn find_key(conn: &Connection, k: Key<'_>) -> Result<Option<Row>, Fault> {
    conn.query_row_cached(
        "SELECT r.status, r.intent, r.reason, r.result, r.sequence, k.key_id \
         FROM operation_keys k JOIN operation_receipts r ON r.key_id = k.key_id \
         WHERE k.actor_kind = ?1 AND k.actor_id = ?2 AND k.resource = ?3 AND k.operation_id = ?4 \
         AND r.pruned_at IS NULL",
        params![k.kind, k.actor, k.resource, k.operation],
        |r| {
            Ok(Row {
                status: r.get(0)?,
                intent: r.get(1)?,
                reason: r.get(2)?,
                result: r.get(3)?,
                sequence: r.get(4)?,
                key_id: r.get(5)?,
            })
        },
    )
    .optional()
    .map_err(integrity)
}

pub(crate) fn receipt(op: &OperationId, row: &Row) -> Result<Receipt, Fault> {
    let bad = |what: &str| Fault::Integrity(format!("stored receipt has an invalid {what}"));
    let status = Status::parse(&row.status).ok_or_else(|| bad("status"))?;
    let sequence = u64::try_from(row.sequence)
        .ok()
        .and_then(|n| Sequence::new(n).ok())
        .ok_or_else(|| bad("sequence"))?;
    let reason = match &row.reason {
        Some(r) => Some(ReceiptReason::parse(r).ok_or_else(|| bad("reason"))?),
        None => None,
    };
    let result = match &row.result {
        Some(r) => Some(serde_json::from_str(r).map_err(|_| bad("result"))?),
        None => None,
    };
    Ok(Receipt {
        operation: op.clone(),
        sequence,
        status,
        reason,
        result,
    })
}

/// Allocate the next durable sequence with a guarded update.
pub(crate) fn next_sequence(tx: &Transaction<'_>) -> Result<i64, Fault> {
    let last: i64 = tx
        .query_row_cached(
            "SELECT last_sequence FROM world WHERE singleton = 1",
            [],
            |r| r.get(0),
        )
        .map_err(integrity)?;
    let next = last
        .checked_add(1)
        .ok_or_else(|| Fault::Integrity("sequence overflow".into()))?;
    expect_one(tx.execute_cached(
        "UPDATE world SET last_sequence = ?1 WHERE singleton = 1 AND last_sequence = ?2",
        params![next, last],
    ))?;
    Ok(next)
}

/// One new terminal outcome to record under a scoped key.
pub(crate) struct Entry<'a> {
    pub(crate) command: &'a str,
    pub(crate) version: &'a str,
    pub(crate) intent: Option<&'a str>,
    pub(crate) status: Status,
    pub(crate) reason: Option<ReceiptReason>,
    pub(crate) result: Option<&'a str>,
    pub(crate) subject: Option<&'a str>,
}

/// Allocate a sequence, insert the scoped key, the receipt and its audit
/// event. The returned row carries the key for movement and ledger links.
pub(crate) fn record(
    tx: &Transaction<'_>,
    s: &Scope,
    era: &EraId,
    e: &Entry<'_>,
    now: i64,
) -> Result<Row, Fault> {
    record_key(tx, Key::of(s), era, e, now)
}

/// [`record`] under explicit key columns.
pub(crate) fn record_key(
    tx: &Transaction<'_>,
    k: Key<'_>,
    era: &EraId,
    e: &Entry<'_>,
    now: i64,
) -> Result<Row, Fault> {
    record_key_by(tx, k, era, e, None, now)
}

/// [`record_key`] for an offline grant: its audit event names `operator`.
pub(crate) fn record_key_by(
    tx: &Transaction<'_>,
    k: Key<'_>,
    era: &EraId,
    e: &Entry<'_>,
    operator: Option<&OperatorName>,
    now: i64,
) -> Result<Row, Fault> {
    let sequence = next_sequence(tx)?;
    expect_one(tx.execute_cached(
        "INSERT INTO operation_keys (actor_kind, actor_id, resource, operation_id) VALUES (?1, ?2, ?3, ?4)",
        params![k.kind, k.actor, k.resource, k.operation],
    ))?;
    let key_id = tx.last_insert_rowid();
    let reason = e.reason.map(ReceiptReason::as_str);
    expect_one(tx.execute_cached(
        "INSERT INTO operation_receipts \
         (key_id, era_id, command, command_version, intent, status, reason, result, sequence, completed_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            key_id,
            era.as_str(),
            e.command,
            e.version,
            e.intent,
            e.status.as_str(),
            reason,
            e.result,
            sequence,
            now
        ],
    ))?;
    let action = format!("{}.{}", e.command, e.status.as_str());
    match operator {
        None => expect_one(tx.execute_cached(
            "INSERT INTO audit_events (sequence, action, subject, at) VALUES (?1, ?2, ?3, ?4)",
            params![sequence, action, e.subject, now],
        ))?,
        Some(op) => expect_one(tx.execute_cached(
            "INSERT INTO audit_events (sequence, action, subject, at, operator) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![sequence, action, e.subject, now, op.as_str()],
        ))?,
    }
    Ok(Row {
        key_id,
        status: e.status.as_str().into(),
        intent: e.intent.map(Into::into),
        reason: reason.map(Into::into),
        result: e.result.map(Into::into),
        sequence,
    })
}

pub(crate) fn outside_era() -> Refusal {
    Refusal::new(
        ErrorCode::HistoryUnavailable,
        "operation is outside the open era",
    )
}
