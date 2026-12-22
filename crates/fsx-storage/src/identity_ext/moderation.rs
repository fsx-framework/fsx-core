// SPDX-License-Identifier: GPL-3.0-only
//! Account bans, lifting, listing, `moderation.check` and offline operator
//! ban management.
//!
//! Identifiers are personal data: they are never logged or echoed in
//! refusals. Online bans enforce rank ordering from `[staff.<role>]` via
//! `account_identifiers`.

use crate::StorageError;
use crate::cached::Cached;
use crate::identity::{
    Entry, SqliteStorage, commit, expect_one, find, integrity, outside_era, receipt, record,
};
use fsx_core::identity::{BanFilter, BanView, CheckView};
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::{Actor, Scope};
use fsx_domain::moderation::{
    BAN_VERSION, Ban, BanDuration, BanId, BanReason, BanTarget, Rank, StaffDef, StaffIdentifier,
    StaffRole, UNBAN_VERSION, Unban, active, may_ban, staff_of,
};
use fsx_types::{AccountId, CharacterId, EraId, ErrorCode, OperatorName, ReceiptReason};
use rusqlite::{Connection, OptionalExtension, params};

pub(crate) type BanRow = (String, String, String, i64, Option<i64>, Option<i64>);
type LiftedBanRow = (String, String, i64, Option<i64>, Option<i64>);

fn bad(what: &str) -> Fault {
    Fault::Integrity(format!("invalid stored ban {what}"))
}

fn account_identifiers(conn: &Connection, account: &str) -> Result<Vec<StaffIdentifier>, Fault> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT provider, identifier FROM account_identifiers WHERE account_id = ?1",
        )
        .map_err(integrity)?;
    let rows: Vec<(String, String)> = stmt
        .query_map([account], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(integrity)?
        .collect::<Result<_, _>>()
        .map_err(integrity)?;
    let mut out = Vec::with_capacity(rows.len());
    for (provider, value) in rows {
        if let Ok(id) = StaffIdentifier::parse(&format!("{provider}:{value}")) {
            out.push(id);
        }
    }
    Ok(out)
}

pub(crate) fn account_rank(
    conn: &Connection,
    staff: &[StaffDef],
    account: &str,
) -> Result<Option<Rank>, Fault> {
    if staff.is_empty() {
        return Ok(None);
    }
    let ids = account_identifiers(conn, account)?;
    Ok(staff_of(staff, &ids).1)
}

pub(crate) fn ban_from_row(row: BanRow, now_ms: i64) -> Result<BanView, Fault> {
    let (ban_id, account_id, reason, created_at_ms, until_ms, revoked_at_ms) = row;
    let is_active = active(until_ms, revoked_at_ms.is_some(), now_ms);
    Ok(BanView {
        ban: BanId::parse(&ban_id).map_err(|_| bad("ID"))?,
        account: AccountId::parse(&account_id).map_err(|_| bad("account"))?,
        reason,
        created_at_ms,
        until_ms,
        revoked_at_ms,
        active: is_active,
    })
}

fn resolve_target(conn: &Connection, target: &BanTarget) -> Result<Option<String>, Fault> {
    match target {
        BanTarget::Account(a) => conn
            .query_row_cached(
                "SELECT account_id FROM accounts WHERE account_id = ?1",
                [a.as_str()],
                |r| r.get(0),
            )
            .optional()
            .map_err(integrity),
        BanTarget::Character(c) => conn
            .query_row_cached(
                "SELECT account_id FROM characters WHERE character_id = ?1",
                [c.as_str()],
                |r| r.get(0),
            )
            .optional()
            .map_err(integrity),
    }
}

pub(crate) fn ban(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &Ban,
    new_ban: &BanId,
    now_ms: i64,
) -> Result<Answer, Fault> {
    let intent = input.intent();
    let staff = s.identity_ext.staff.clone();
    let low = s.low_space();
    let tx = match s.begin()? {
        Ok(tx) => tx,
        Err(r) => return Ok(Err(r)),
    };
    if let Some(row) = find(&tx, scope)? {
        if row.status == "cancelled" || row.intent.as_deref() == Some(&intent) {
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
    let Actor::Character(actor_char) = &scope.actor else {
        return Err(bad("actor"));
    };
    let actor_account: String = tx
        .query_row_cached(
            "SELECT account_id FROM characters WHERE character_id = ?1",
            [actor_char.as_str()],
            |r| r.get(0),
        )
        .map_err(integrity)?;
    let Some(target_account) = resolve_target(&tx, &input.target)? else {
        return Ok(Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "ban target does not exist",
        )));
    };
    let actor_rank = account_rank(&tx, &staff, &actor_account)?;
    let target_rank = account_rank(&tx, &staff, &target_account)?;
    if !may_ban(actor_rank, target_rank) {
        return Ok(Err(Refusal::new(
            ErrorCode::Forbidden,
            "cannot ban a staff account of equal or higher rank",
        )));
    }
    let until_ms = input.duration.until(now_ms);
    let result = serde_json::json!({
        "banId": new_ban.as_str(),
        "until": until_ms.map(|t| t.to_string()),
    })
    .to_string();
    let row = record(
        &tx,
        scope,
        era,
        &Entry {
            command: "moderation.ban",
            version: BAN_VERSION,
            intent: Some(&intent),
            status: Status::Committed,
            reason: None,
            result: Some(&result),
            subject: Some(target_account.as_str()),
        },
        now_ms / 1000,
    )?;
    expect_one(tx.execute_cached(
        "INSERT INTO bans (ban_id, account_id, reason, created_at_ms, until_ms, key_id, operator) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
        params![
            new_ban.as_str(),
            target_account,
            input.reason.as_str(),
            now_ms,
            until_ms,
            row.key_id,
        ],
    ))?;
    crate::identity_admin::snapshot_tokens(&tx, new_ban, &target_account).map_err(integrity)?;
    commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}

pub(crate) fn unban(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &Unban,
    now_ms: i64,
) -> Result<Answer, Fault> {
    let intent = input.intent();
    let low = s.low_space();
    let tx = match s.begin()? {
        Ok(tx) => tx,
        Err(r) => return Ok(Err(r)),
    };
    if let Some(row) = find(&tx, scope)? {
        if row.status == "cancelled" || row.intent.as_deref() == Some(&intent) {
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
    let existing: Option<(String, Option<i64>)> = tx
        .query_row_cached(
            "SELECT account_id, revoked_at_ms FROM bans WHERE ban_id = ?1",
            [input.ban.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(integrity)?;
    let Some((account_id, revoked)) = existing else {
        return Ok(Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "ban does not exist",
        )));
    };
    let (status, reason, result) = if revoked.is_some() {
        (Status::Declined, Some(ReceiptReason::StateChanged), None)
    } else {
        let out = serde_json::json!({
            "banId": input.ban.as_str(),
            "revokedAt": now_ms.to_string(),
        })
        .to_string();
        (Status::Committed, None, Some(out))
    };
    let row = record(
        &tx,
        scope,
        era,
        &Entry {
            command: "moderation.unban",
            version: UNBAN_VERSION,
            intent: Some(&intent),
            status,
            reason,
            result: result.as_deref(),
            subject: Some(account_id.as_str()),
        },
        now_ms / 1000,
    )?;
    if status == Status::Committed {
        expect_one(tx.execute_cached(
            "UPDATE bans SET revoked_at_ms = ?1, revoke_reason = ?2, revoke_key_id = ?3 \
             WHERE ban_id = ?4 AND revoked_at_ms IS NULL",
            params![
                now_ms,
                input.reason.as_str(),
                row.key_id,
                input.ban.as_str()
            ],
        ))?;
    }
    commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}

pub(crate) fn bans_page(
    conn: &Connection,
    filter: BanFilter,
    after: Option<(i64, &BanId)>,
    limit: usize,
    now_ms: i64,
) -> Result<Result<Vec<BanView>, Refusal>, Fault> {
    let filter_sql = match filter {
        BanFilter::All => "1 = 1",
        BanFilter::Active => "revoked_at_ms IS NULL AND (until_ms IS NULL OR until_ms > ?1)",
        BanFilter::Inactive => {
            "revoked_at_ms IS NOT NULL OR (until_ms IS NOT NULL AND until_ms <= ?1)"
        }
    };
    let cursor_sql = if after.is_some() {
        "AND (created_at_ms < ?2 OR (created_at_ms = ?2 AND ban_id < ?3))"
    } else {
        ""
    };
    let sql = format!(
        "SELECT ban_id, account_id, reason, created_at_ms, until_ms, revoked_at_ms \
         FROM bans WHERE ({filter_sql}) {cursor_sql} \
         ORDER BY created_at_ms DESC, ban_id DESC LIMIT ?4"
    );
    let mut stmt = conn.prepare(&sql).map_err(integrity)?;
    let (after_ms, after_id) = match after {
        Some((t, b)) => (t, b.as_str()),
        None => (0, ""),
    };
    let rows: Vec<BanRow> = stmt
        .query_map(
            params![
                now_ms,
                after_ms,
                after_id,
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .map_err(integrity)?
        .collect::<Result<_, _>>()
        .map_err(integrity)?;
    rows.into_iter()
        .map(|row| ban_from_row(row, now_ms))
        .collect::<Result<Vec<_>, Fault>>()
        .map(Ok)
}

pub(crate) fn check(
    conn: &Connection,
    staff_defs: &[StaffDef],
    identifiers: &[StaffIdentifier],
    now_ms: i64,
) -> Result<Result<CheckView, Refusal>, Fault> {
    let staff: Vec<StaffRole> = staff_of(staff_defs, identifiers)
        .0
        .into_iter()
        .cloned()
        .collect();
    if identifiers.is_empty() {
        return Ok(Ok(CheckView { ban: None, staff }));
    }
    let mut accounts = std::collections::BTreeSet::new();
    let mut find_acc = conn
        .prepare_cached(
            "SELECT account_id FROM account_identifiers WHERE provider = ?1 AND identifier = ?2",
        )
        .map_err(integrity)?;
    for id in identifiers {
        let found: Option<String> = find_acc
            .query_row(params![id.provider(), id.value()], |r| r.get(0))
            .optional()
            .map_err(integrity)?;
        if let Some(a) = found {
            accounts.insert(a);
        }
    }
    let mut best: Option<BanView> = None;
    let mut find_ban = conn
        .prepare_cached(
            "SELECT ban_id, account_id, reason, created_at_ms, until_ms, revoked_at_ms \
             FROM bans WHERE account_id = ?1 AND revoked_at_ms IS NULL \
             AND (until_ms IS NULL OR until_ms > ?2) \
             ORDER BY (until_ms IS NULL) DESC, until_ms DESC, created_at_ms DESC, ban_id DESC LIMIT 1",
        )
        .map_err(integrity)?;
    for acc in accounts {
        let row: Option<BanRow> = find_ban
            .query_row(params![acc, now_ms], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .optional()
            .map_err(integrity)?;
        if let Some(r) = row {
            let candidate = ban_from_row(r, now_ms)?;
            let replace = match &best {
                None => true,
                Some(prev) => match (prev.until_ms, candidate.until_ms) {
                    (None, Some(_)) => false,
                    (Some(_), None) => true,
                    (Some(a), Some(b)) => (b, candidate.created_at_ms) > (a, prev.created_at_ms),
                    (None, None) => candidate.created_at_ms > prev.created_at_ms,
                },
            };
            if replace {
                best = Some(candidate);
            }
        }
    }
    Ok(Ok(CheckView { ban: best, staff }))
}

/// Offline operator command: `fsx-server bans add`.
pub fn add_ban(
    conn: &mut Connection,
    target: &BanTarget,
    reason: &BanReason,
    duration: BanDuration,
    ban_id: &BanId,
    operator: &OperatorName,
    now_ms: i64,
) -> Result<BanView, StorageError> {
    crate::offline::grant(conn, |tx| {
        let account_id = resolve_target(tx, target)
            .map_err(|e| StorageError::Failed(e.to_string()))?
            .ok_or_else(|| {
                StorageError::refused(match target {
                    BanTarget::Character(c) => crate::characters::unknown(c.as_str()),
                    BanTarget::Account(_) => "no account has that ID in this world".into(),
                })
            })?;
        let until_ms = duration.until(now_ms);
        tx.execute_cached(
            "INSERT INTO bans (ban_id, account_id, reason, created_at_ms, until_ms, key_id, operator) \
             VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6)",
            params![
                ban_id.as_str(),
                account_id,
                reason.as_str(),
                now_ms,
                until_ms,
                operator.as_str(),
            ],
        )
        .map_err(|e| StorageError::failed("ban add", e))?;
        crate::identity_admin::snapshot_tokens(tx, ban_id, &account_id)
            .map_err(|e| StorageError::failed("ban add tokens", e))?;
        let subject = serde_json::json!({
            "banId": ban_id.as_str(),
            "accountId": account_id,
        })
        .to_string();
        tx.execute_cached(
            "INSERT INTO audit_events (sequence, action, subject, at, operator) \
             VALUES (NULL, 'moderation.ban.offline', ?1, ?2, ?3)",
            params![subject, now_ms / 1000, operator.as_str()],
        )
        .map_err(|e| StorageError::failed("ban add audit", e))?;
        let view = BanView {
            ban: ban_id.clone(),
            account: AccountId::parse(&account_id)
                .map_err(|_| StorageError::Failed("stored account ID is invalid".into()))?,
            reason: reason.as_str().to_owned(),
            created_at_ms: now_ms,
            until_ms,
            revoked_at_ms: None,
            active: active(until_ms, false, now_ms),
        };
        Ok((view, true))
    })
}

/// Offline operator command: `fsx-server bans remove`.
pub fn remove_ban(
    conn: &mut Connection,
    ban_id: &BanId,
    reason: &BanReason,
    operator: &OperatorName,
    now_ms: i64,
) -> Result<BanView, StorageError> {
    crate::offline::grant(conn, |tx| {
        let row: Option<LiftedBanRow> = tx
            .query_row_cached(
                "SELECT account_id, reason, created_at_ms, until_ms, revoked_at_ms \
                 FROM bans WHERE ban_id = ?1",
                [ban_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(|e| StorageError::failed("ban remove", e))?;
        let Some((account_id, orig_reason, created_at_ms, until_ms, revoked)) = row else {
            return Err(StorageError::refused("no ban has that ID in this world"));
        };
        if revoked.is_some() {
            return Err(StorageError::refused("that ban was already lifted"));
        }
        let updated = tx
            .execute_cached(
                "UPDATE bans SET revoked_at_ms = ?1, revoke_reason = ?2, revoke_operator = ?3 \
                 WHERE ban_id = ?4 AND revoked_at_ms IS NULL",
                params![now_ms, reason.as_str(), operator.as_str(), ban_id.as_str()],
            )
            .map_err(|e| StorageError::failed("ban remove", e))?;
        if updated != 1 {
            return Err(StorageError::Failed(
                "ban lift changed unexpected row count".into(),
            ));
        }
        let subject = serde_json::json!({
            "banId": ban_id.as_str(),
            "accountId": account_id,
        })
        .to_string();
        tx.execute_cached(
            "INSERT INTO audit_events (sequence, action, subject, at, operator) \
             VALUES (NULL, 'moderation.unban.offline', ?1, ?2, ?3)",
            params![subject, now_ms / 1000, operator.as_str()],
        )
        .map_err(|e| StorageError::failed("ban remove audit", e))?;
        let view = BanView {
            ban: ban_id.clone(),
            account: AccountId::parse(&account_id)
                .map_err(|_| StorageError::Failed("stored account ID is invalid".into()))?,
            reason: orig_reason,
            created_at_ms,
            until_ms,
            revoked_at_ms: Some(now_ms),
            active: false,
        };
        Ok((view, true))
    })
}

/// Offline operator command: `fsx-server bans list`.
pub fn list_bans(
    conn: &Connection,
    filter: BanFilter,
    limit: usize,
    now_ms: i64,
) -> Result<Vec<BanView>, StorageError> {
    match bans_page(conn, filter, None, limit, now_ms)
        .map_err(|e| StorageError::Failed(e.to_string()))?
    {
        Ok(list) => Ok(list),
        Err(r) => Err(StorageError::refused(r.message)),
    }
}

/// Target helper for CLI parsing.
pub fn parse_ban_target(
    character: Option<&str>,
    account: Option<&str>,
) -> Result<BanTarget, StorageError> {
    match (character, account) {
        (Some(c), None) => Ok(BanTarget::Character(
            CharacterId::parse(c).map_err(|e| StorageError::refused(e.to_string()))?,
        )),
        (None, Some(a)) => Ok(BanTarget::Account(
            AccountId::parse(a).map_err(|e| StorageError::refused(e.to_string()))?,
        )),
        _ => Err(StorageError::refused(
            "give exactly one of --character or --account",
        )),
    }
}
