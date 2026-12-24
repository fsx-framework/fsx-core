// SPDX-License-Identifier: GPL-3.0-only
//! Character admin: renames, hiding a character for good and per-account
//! slots, by staff through `character.admin` (durable receipts) or by an
//! operator from the CLI (audited, naming the operator). Each change is
//! journalled before the row it changes, as the triggers of the migration
//! require. Nothing here deletes a row: a hidden character keeps its money,
//! items and ledgers.

use super::{open, slot_limit};
use crate::StorageError;
use crate::cached::Cached;
use crate::identity::{Entry, SqliteStorage, integrity, receipt, record};
use crate::tx::Transaction;
use fsx_core::admin::IdentityEvent;
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::Scope;
use fsx_domain::admin::{ADMIN_VERSION, ForceDelete, Rename, SetSlots, Slots};
use fsx_domain::groups::StaffReason;
use fsx_types::{CharacterId, EraId, ErrorCode, OperatorName, ReceiptReason};
use rusqlite::{Connection, OptionalExtension, params};

/// Who makes an admin change: a committed receipt's key or an operator.
#[derive(Clone, Copy)]
enum By<'a> {
    Receipt(i64),
    Operator(&'a str),
}

impl By<'_> {
    fn columns(self) -> (Option<i64>, Option<String>) {
        match self {
            By::Receipt(k) => (Some(k), None),
            By::Operator(o) => (None, Some(o.to_owned())),
        }
    }
}

struct Target {
    account: String,
    name: String,
    status: String,
    profiled: bool,
}

fn target(conn: &Connection, character: &CharacterId) -> rusqlite::Result<Option<Target>> {
    conn.query_row_cached(
        "SELECT c.account_id, c.display_name, c.status, \
         EXISTS (SELECT 1 FROM character_profiles p WHERE p.character_id = c.character_id) \
         FROM characters c WHERE c.character_id = ?1",
        [character.as_str()],
        |r| {
            Ok(Target {
                account: r.get(0)?,
                name: r.get(1)?,
                status: r.get(2)?,
                profiled: r.get(3)?,
            })
        },
    )
    .optional()
}

fn unknown() -> Refusal {
    Refusal::new(ErrorCode::InvalidArgument, "characterId is not a character")
}

/// Why a rename of `t` is declined, if it is: an inactive character, one
/// selected now, or names for a character without a profile.
fn rename_declined(t: &Target, input: &Rename, selected: bool) -> Option<ReceiptReason> {
    if t.status != "active" || (input.names.is_some() && !t.profiled) {
        Some(ReceiptReason::PolicyDenied)
    } else if selected {
        Some(ReceiptReason::StateChanged)
    } else {
        None
    }
}

fn apply_rename(
    tx: &Transaction<'_>,
    input: &Rename,
    old: &str,
    by: By<'_>,
    now_ms: i64,
) -> rusqlite::Result<()> {
    let (key_id, operator) = by.columns();
    let (first, last) = match &input.names {
        Some((f, l)) => (Some(f.as_str()), Some(l.as_str())),
        None => (None, None),
    };
    tx.execute_cached(
        "INSERT INTO character_renames (character_id, old_name, new_name, new_first, new_last, \
         reason, key_id, operator, at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            input.character.as_str(),
            old,
            input.display_name.as_str(),
            first,
            last,
            input.reason.as_str(),
            key_id,
            operator,
            now_ms
        ],
    )?;
    tx.execute_cached(
        "UPDATE characters SET display_name = ?1 WHERE character_id = ?2",
        params![input.display_name.as_str(), input.character.as_str()],
    )?;
    if input.names.is_some() {
        tx.execute_cached(
            "UPDATE character_profiles SET first_name = ?1, last_name = ?2 WHERE character_id = ?3",
            params![first, last, input.character.as_str()],
        )?;
    }
    Ok(())
}

fn apply_hide(
    tx: &Transaction<'_>,
    character: &CharacterId,
    reason: &StaffReason,
    by: By<'_>,
    now_ms: i64,
) -> rusqlite::Result<()> {
    let (key_id, operator) = by.columns();
    tx.execute_cached(
        "INSERT INTO character_hides (character_id, reason, key_id, operator, at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            character.as_str(),
            reason.as_str(),
            key_id,
            operator,
            now_ms
        ],
    )?;
    tx.execute_cached(
        "UPDATE characters SET status = 'hidden', deleted_at = coalesce(deleted_at, ?1) \
         WHERE character_id = ?2",
        params![now_ms / 1000, character.as_str()],
    )?;
    Ok(())
}

fn highest_active_slot(conn: &Connection, account: &str) -> rusqlite::Result<u32> {
    conn.query_row_cached(
        "SELECT coalesce(max(slot), 0) FROM characters WHERE account_id = ?1 AND status = 'active'",
        [account],
        |r| r.get(0),
    )
}

fn apply_slots(
    tx: &Transaction<'_>,
    account: &str,
    slots: Slots,
    reason: &StaffReason,
    by: By<'_>,
    now_ms: i64,
) -> rusqlite::Result<()> {
    let (key_id, operator) = by.columns();
    tx.execute_cached(
        "INSERT INTO account_slot_changes (account_id, slots, reason, key_id, operator, at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            account,
            slots.get(),
            reason.as_str(),
            key_id,
            operator,
            now_ms
        ],
    )?;
    tx.execute_cached(
        "INSERT INTO account_slots (account_id, slots) VALUES (?1, ?2) \
         ON CONFLICT (account_id) DO UPDATE SET slots = excluded.slots",
        params![account, slots.get()],
    )?;
    Ok(())
}

/// Record a durable admin command's terminal outcome.
fn entry<'a>(
    command: &'a str,
    intent: &'a str,
    decided: Result<&'a str, ReceiptReason>,
    subject: &'a str,
) -> Entry<'a> {
    Entry {
        command,
        version: ADMIN_VERSION,
        intent: Some(intent),
        status: if decided.is_ok() {
            Status::Committed
        } else {
            Status::Declined
        },
        reason: decided.err(),
        result: decided.ok(),
        subject: Some(subject),
    }
}

pub(super) fn rename(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &Rename,
    selected: bool,
    now_ms: i64,
) -> Result<Answer, Fault> {
    let intent = input.intent();
    let op = match open(s, scope, era, &intent)? {
        Ok(op) => op,
        Err(a) => return Ok(a),
    };
    let Some(t) = target(&op.tx, &input.character).map_err(integrity)? else {
        return Ok(Err(unknown()));
    };
    let result = serde_json::json!({
        "characterId": input.character.as_str(),
        "displayName": input.display_name.as_str(),
    })
    .to_string();
    let decided = match rename_declined(&t, input, selected) {
        Some(r) => Err(r),
        None => Ok(result.as_str()),
    };
    let subject = input.character.as_str();
    let row = record(
        &op.tx,
        scope,
        era,
        &entry("character.rename", &intent, decided, subject),
        now_ms / 1000,
    )?;
    if decided.is_ok() {
        apply_rename(&op.tx, input, &t.name, By::Receipt(row.key_id), now_ms).map_err(integrity)?;
    }
    op.commit()?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}

pub(super) fn force_delete(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &ForceDelete,
    selected: bool,
    now_ms: i64,
) -> Result<(Answer, Option<IdentityEvent>), Fault> {
    let intent = input.intent();
    let op = match open(s, scope, era, &intent)? {
        Ok(op) => op,
        Err(a) => return Ok((a, None)),
    };
    let Some(t) = target(&op.tx, &input.character).map_err(integrity)? else {
        return Ok((Err(unknown()), None));
    };
    let result = serde_json::json!({"characterId": input.character.as_str()}).to_string();
    let decided = if t.status == "hidden" || selected {
        Err(ReceiptReason::StateChanged)
    } else {
        Ok(result.as_str())
    };
    let row = record(
        &op.tx,
        scope,
        era,
        &entry(
            "character.forceDelete",
            &intent,
            decided,
            input.character.as_str(),
        ),
        now_ms / 1000,
    )?;
    if decided.is_ok() {
        apply_hide(
            &op.tx,
            &input.character,
            &input.reason,
            By::Receipt(row.key_id),
            now_ms,
        )
        .map_err(integrity)?;
    }
    op.commit()?;
    let event = decided.is_ok().then(|| IdentityEvent::Deleted {
        character: input.character.clone(),
        hidden: true,
    });
    Ok((Ok(receipt(&scope.operation, &row)?), event))
}

pub(super) fn set_slots(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &SetSlots,
    now_ms: i64,
) -> Result<Answer, Fault> {
    let intent = input.intent();
    let op = match open(s, scope, era, &intent)? {
        Ok(op) => op,
        Err(a) => return Ok(a),
    };
    let Some(t) = target(&op.tx, &input.character).map_err(integrity)? else {
        return Ok(Err(unknown()));
    };
    let result = serde_json::json!({
        "characterId": input.character.as_str(),
        "slots": input.slots.get(),
    })
    .to_string();
    // An active character in a slot above the new number keeps it: refuse.
    let decided = if highest_active_slot(&op.tx, &t.account).map_err(integrity)? > input.slots.get()
    {
        Err(ReceiptReason::PolicyDenied)
    } else {
        Ok(result.as_str())
    };
    let row = record(
        &op.tx,
        scope,
        era,
        &entry(
            "character.setSlots",
            &intent,
            decided,
            input.character.as_str(),
        ),
        now_ms / 1000,
    )?;
    if decided.is_ok() {
        apply_slots(
            &op.tx,
            &t.account,
            input.slots,
            &input.reason,
            By::Receipt(row.key_id),
            now_ms,
        )
        .map_err(integrity)?;
    }
    op.commit()?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}

fn failed(what: &'static str) -> impl Fn(rusqlite::Error) -> StorageError {
    move |e| StorageError::failed(what, e)
}

fn audit(
    tx: &Transaction<'_>,
    action: &str,
    subject: serde_json::Value,
    operator: &OperatorName,
    now_ms: i64,
) -> Result<(), StorageError> {
    tx.execute_cached(
        "INSERT INTO audit_events (sequence, action, subject, at, operator) \
         VALUES (NULL, ?1, ?2, ?3, ?4)",
        params![
            action,
            subject.to_string(),
            now_ms / 1000,
            operator.as_str()
        ],
    )
    .map_err(failed("admin audit"))?;
    Ok(())
}

fn offline_target(tx: &Transaction<'_>, character: &CharacterId) -> Result<Target, StorageError> {
    target(tx, character)
        .map_err(failed("character admin"))?
        .ok_or_else(|| StorageError::refused(crate::characters::unknown(character.as_str())))
}

/// Offline operator command: `fsx-server characters rename`. The core is
/// stopped (the caller holds the world lock), so nothing is selected.
pub fn rename_offline(
    conn: &mut Connection,
    input: &Rename,
    operator: &OperatorName,
    now_ms: i64,
) -> Result<(), StorageError> {
    crate::offline::grant(conn, |tx| {
        let t = offline_target(tx, &input.character)?;
        match rename_declined(&t, input, false) {
            Some(_) if t.status != "active" => {
                return Err(StorageError::refused(
                    "only an active character can be renamed",
                ));
            }
            Some(_) => {
                return Err(StorageError::refused(
                    "first and last names need a character with a profile",
                ));
            }
            None => {}
        }
        apply_rename(tx, input, &t.name, By::Operator(operator.as_str()), now_ms)
            .map_err(failed("character rename"))?;
        let subject = serde_json::json!({
            "characterId": input.character.as_str(),
            "displayName": input.display_name.as_str(),
            "reason": input.reason.as_str(),
        });
        audit(tx, "character.renamed.offline", subject, operator, now_ms)?;
        Ok(((), true))
    })
}

/// Offline operator command: `fsx-server characters delete --force`.
pub fn hide_offline(
    conn: &mut Connection,
    character: &CharacterId,
    reason: &StaffReason,
    operator: &OperatorName,
    now_ms: i64,
) -> Result<(), StorageError> {
    crate::offline::grant(conn, |tx| {
        let t = offline_target(tx, character)?;
        if t.status == "hidden" {
            return Err(StorageError::refused(
                "that character is already deleted for good",
            ));
        }
        apply_hide(
            tx,
            character,
            reason,
            By::Operator(operator.as_str()),
            now_ms,
        )
        .map_err(failed("character delete"))?;
        let subject = serde_json::json!({
            "characterId": character.as_str(),
            "reason": reason.as_str(),
        });
        audit(tx, "character.hidden.offline", subject, operator, now_ms)?;
        Ok(((), true))
    })
}

/// Offline operator command: `fsx-server accounts slots`. `account` is
/// an account ID; the answer is the previous number.
pub fn set_slots_offline(
    conn: &mut Connection,
    account: &fsx_types::AccountId,
    slots: Slots,
    everyone: Slots,
    reason: &StaffReason,
    operator: &OperatorName,
    now_ms: i64,
) -> Result<u32, StorageError> {
    crate::offline::grant(conn, |tx| {
        let exists: bool = tx
            .query_row_cached(
                "SELECT EXISTS (SELECT 1 FROM accounts WHERE account_id = ?1)",
                [account.as_str()],
                |r| r.get(0),
            )
            .map_err(failed("account slots"))?;
        if !exists {
            return Err(StorageError::refused(
                "no account has that ID in this world",
            ));
        }
        if highest_active_slot(tx, account.as_str()).map_err(failed("account slots"))? > slots.get()
        {
            return Err(StorageError::refused(
                "an active character of that account sits in a slot above that number",
            ));
        }
        let before = slot_limit(tx, account.as_str(), everyone).map_err(failed("account slots"))?;
        apply_slots(
            tx,
            account.as_str(),
            slots,
            reason,
            By::Operator(operator.as_str()),
            now_ms,
        )
        .map_err(failed("account slots"))?;
        let subject = serde_json::json!({
            "accountId": account.as_str(),
            "slots": slots.get(),
            "reason": reason.as_str(),
        });
        audit(tx, "account.slots.offline", subject, operator, now_ms)?;
        Ok((before, true))
    })
}
