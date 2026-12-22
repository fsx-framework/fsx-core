// SPDX-License-Identifier: GPL-3.0-only
//! The per-character payroll pause: `money.setPayroll`, a resource-level
//! staff call. Each commit journals the character's paused flag with its
//! reason; the latest entry is the current state, and payroll skips a paused
//! character.

use super::{Begun, Head, begin, commit_plain, decline, settings};
use crate::cached::Cached;
use crate::identity::{SqliteStorage, commit, expect_one, integrity, receipt};
use fsx_core::outcome::{Answer, Fault};
use fsx_core::storage::Scope;
use fsx_domain::joint::{PAYROLL_PAUSE_VERSION, SetPayroll};
use fsx_types::{CharacterId, EraId, ReceiptReason};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;

/// Whether `character`'s paychecks are paused.
pub(crate) fn paused(conn: &Connection, character: &CharacterId) -> Result<bool, Fault> {
    let latest: Option<i64> = conn
        .prepare_cached(
            "SELECT paused FROM payroll_pause_changes WHERE character_id = ?1 \
             ORDER BY change_id DESC LIMIT 1",
        )
        .and_then(|mut st| st.query_row([character.as_str()], |r| r.get(0)).optional())
        .map_err(integrity)?;
    Ok(latest == Some(1))
}

/// Durable `money.setPayroll`: `RECIPIENT_UNAVAILABLE` for a character
/// that is not active. Setting the state it already has commits too.
pub(crate) fn set(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &SetPayroll,
    now: i64,
) -> Result<Answer, Fault> {
    if let Err(r) = settings(s) {
        return Ok(Err(r));
    }
    let intent = input.intent();
    let tx = match begin(s, scope, era, &intent)? {
        Begun::Answered(a) => return Ok(a),
        Begun::Fresh { tx } => tx,
    };
    let head = Head {
        command: "money.setPayroll",
        version: PAYROLL_PAUSE_VERSION,
        intent: &intent,
        subject: input.character.as_str(),
    };
    let row = if !super::wallets::active(&tx, &input.character)? {
        decline(
            &tx,
            scope,
            era,
            &head,
            ReceiptReason::RecipientUnavailable,
            now,
        )?
    } else {
        let was = paused(&tx, &input.character)?;
        let row = commit_plain(
            &tx,
            scope,
            era,
            &head,
            |_| {
                json!({
                    "characterId": input.character.as_str(),
                    "paused": input.paused,
                    "changed": was != input.paused,
                })
            },
            now,
        )?;
        expect_one(tx.execute_cached(
            "INSERT INTO payroll_pause_changes (key_id, character_id, paused, reason, at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                row.key_id,
                input.character.as_str(),
                i64::from(input.paused),
                input.reason.as_str(),
                now
            ],
        ))?;
        row
    };
    commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}

/// Independent checks for `fsx-server reconcile`.
pub(crate) const CHECKS: &[(&str, &str)] = &[(
    // Each pause entry belongs to a committed `money.setPayroll` of its
    // character and state, and no payroll paid a character paused at
    // the run.
    "payrollPausesMatchTheirReceipts",
    "SELECT CAST(c.change_id AS TEXT) FROM payroll_pause_changes c \
         LEFT JOIN operation_receipts r ON r.key_id = c.key_id \
         WHERE r.status IS NOT 'committed' OR r.command IS NOT 'money.setPayroll' \
           OR (r.pruned_at IS NULL AND (c.character_id IS NOT json_extract(r.intent, '$[2]') \
             OR c.paused IS NOT json_extract(r.intent, '$[3]'))) \
         UNION ALL SELECT p.ledger_id FROM payroll_payments p \
         JOIN payroll_runs run ON run.interval_start = p.interval_start \
         WHERE (SELECT c.paused FROM payroll_pause_changes c \
           JOIN operation_receipts r ON r.key_id = c.key_id \
           JOIN operation_receipts pr ON pr.key_id = run.key_id \
           WHERE c.character_id = p.character_id AND r.sequence < pr.sequence \
           ORDER BY c.change_id DESC LIMIT 1) = 1 \
         ORDER BY 1",
)];
