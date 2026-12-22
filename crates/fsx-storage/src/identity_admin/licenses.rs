// SPDX-License-Identifier: GPL-3.0-only
//! Licences: one record per character and licence, each at its journal's
//! latest version. A change journals first, then writes the record, as the
//! triggers of the migration require.

use super::{bad, open};
use crate::cached::Cached;
use crate::identity::{Entry, SqliteStorage, expect_one, integrity, receipt, record};
use fsx_core::admin::{Authority, IdentityEvent};
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::Scope;
use fsx_domain::admin::{
    ChangeLicense, LICENSE_VERSION, LicenseAction, LicenseId, LicenseRecord, LicenseStatus,
    suspension_in_range,
};
use fsx_types::{CharacterId, EraId, ErrorCode, ReceiptReason};
use rusqlite::{Connection, OptionalExtension, params};

type Row = (String, String, i64, Option<i64>, Option<i64>, i64);

fn from_row(row: Row) -> Result<LicenseRecord, Fault> {
    let (id, status, issued, expires, until, version) = row;
    Ok(LicenseRecord {
        license: LicenseId::parse(&id).map_err(|_| bad("licence ID"))?,
        status: LicenseStatus::parse(&status).ok_or_else(|| bad("licence status"))?,
        issued_at_ms: issued,
        expires_at_ms: expires,
        suspended_until_ms: until,
        version: u32::try_from(version).map_err(|_| bad("licence version"))?,
    })
}

const COLUMNS: &str =
    "license_id, status, issued_at_ms, expires_at_ms, suspended_until_ms, version";

fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
    ))
}

/// Every stored licence of a character, by ID.
pub(super) fn stored(
    conn: &Connection,
    character: &CharacterId,
) -> Result<Vec<LicenseRecord>, Fault> {
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {COLUMNS} FROM character_licenses WHERE character_id = ?1 ORDER BY license_id"
        ))
        .map_err(integrity)?;
    let rows = stmt
        .query_map([character.as_str()], read)
        .map_err(integrity)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(integrity)?;
    rows.into_iter().map(from_row).collect()
}

fn result_json(character: &CharacterId, r: &LicenseRecord) -> String {
    serde_json::json!({
        "characterId": character.as_str(),
        "licenseId": r.license.as_str(),
        "status": r.status.as_str(),
        "version": r.version.to_string(),
        "issuedAt": r.issued_at_ms.to_string(),
        "expiresAt": r.expires_at_ms.map(|t| t.to_string()),
        "suspendedUntil": r.suspended_until_ms.map(|t| t.to_string()),
    })
    .to_string()
}

/// `licenses.issue`, `licenses.suspend` or `licenses.revoke`: an inactive
/// target, an actor without issuer standing, or a change the record does
/// not allow is declined; a new commit raises `license.changed`.
pub(super) fn change(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &ChangeLicense,
    authority: Authority,
    now_ms: i64,
) -> Result<(Answer, Option<IdentityEvent>), Fault> {
    let configured = s
        .identity_admin
        .licenses
        .iter()
        .any(|(id, _)| *id == input.license);
    if !configured {
        return Ok((
            Err(Refusal::new(
                ErrorCode::InvalidArgument,
                "licenseId is not a configured licence",
            )),
            None,
        ));
    }
    let intent = input.intent();
    let op = match open(s, scope, era, &intent)? {
        Ok(op) => op,
        Err(a) => return Ok((a, None)),
    };
    // After the receipt lookup: a retry answers its stored outcome even
    // once its suspension's end has passed.
    if let LicenseAction::Suspend { until_ms } = input.action
        && !suspension_in_range(until_ms, now_ms)
    {
        return Ok((
            Err(Refusal::new(
                ErrorCode::InvalidArgument,
                "until must be in the future and at most a year ahead",
            )),
            None,
        ));
    }
    let character = &input.character;
    let active: bool = op
        .tx
        .query_row_cached(
            "SELECT EXISTS (SELECT 1 FROM characters WHERE character_id = ?1 AND status = 'active')",
            [character.as_str()],
            |r| r.get(0),
        )
        .map_err(integrity)?;
    let current = op
        .tx
        .query_row_cached(
            &format!(
                "SELECT {COLUMNS} FROM character_licenses WHERE character_id = ?1 AND license_id = ?2"
            ),
            params![character.as_str(), input.license.as_str()],
            read,
        )
        .optional()
        .map_err(integrity)?
        .map(from_row)
        .transpose()?;
    let planned = if !active || authority == (Authority::Issuer { allowed: false }) {
        Err(ReceiptReason::PolicyDenied)
    } else {
        // The configured expiry, resolved by the server, rides in the input.
        input.plan(current.as_ref(), now_ms)
    };
    let (status, reason, result) = match &planned {
        Ok(next) => (Status::Committed, None, Some(result_json(character, next))),
        Err(r) => (Status::Declined, Some(*r), None),
    };
    let row = record(
        &op.tx,
        scope,
        era,
        &Entry {
            command: input.action.command(),
            version: LICENSE_VERSION,
            intent: Some(&intent),
            status,
            reason,
            result: result.as_deref(),
            subject: Some(character.as_str()),
        },
        now_ms / 1000,
    )?;
    let Ok(next) = planned else {
        op.commit()?;
        return Ok((Ok(receipt(&scope.operation, &row)?), None));
    };
    let version = i64::from(next.version);
    expect_one(op.tx.execute_cached(
        "INSERT INTO license_changes (key_id, character_id, license_id, change, status, version, \
         issued_at_ms, expires_at_ms, suspended_until_ms, reason, at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            row.key_id,
            character.as_str(),
            input.license.as_str(),
            input.action.change(),
            next.status.as_str(),
            version,
            next.issued_at_ms,
            next.expires_at_ms,
            next.suspended_until_ms,
            input.reason.as_str(),
            now_ms
        ],
    ))?;
    let values = params![
        character.as_str(),
        input.license.as_str(),
        next.status.as_str(),
        next.issued_at_ms,
        next.expires_at_ms,
        next.suspended_until_ms,
        version
    ];
    if current.is_none() {
        expect_one(op.tx.execute_cached(
            "INSERT INTO character_licenses (character_id, license_id, status, issued_at_ms, \
             expires_at_ms, suspended_until_ms, version) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            values,
        ))?;
    } else {
        expect_one(op.tx.execute_cached(
            "UPDATE character_licenses SET status = ?3, issued_at_ms = ?4, expires_at_ms = ?5, \
             suspended_until_ms = ?6, version = ?7 WHERE character_id = ?1 AND license_id = ?2",
            values,
        ))?;
    }
    op.commit()?;
    let event = IdentityEvent::License {
        character: character.clone(),
        license: input.license.clone(),
        status: next.status,
        version: next.version,
    };
    Ok((Ok(receipt(&scope.operation, &row)?), Some(event)))
}
