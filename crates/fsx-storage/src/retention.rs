// SPDX-License-Identifier: GPL-3.0-only
//! Era pruning.
//!
//! A sealed era is pruned at least seven days after it was sealed, and only
//! with a verified backup that already holds the era sealed with every
//! receipt body this prune drops. Pruning compacts the era's receipts in
//! place: each keeps its scoped key, era, command, status, reason, sequence
//! and completion time, the links its audit event, ledger transaction,
//! movement, sale and group journal rows rely on, and loses its intent and
//! result. Nothing else is touched. A later lookup, duplicate or resolution
//! of an ID from that era answers `HISTORY_UNAVAILABLE` and never executes.
//!
//! The age check uses the caller's clock; migration 0007 enforces the same
//! seven-day floor on the stored prune time, so no build can prune earlier.

use crate::StorageError;
use crate::backup::{Manifest, verify};
use crate::world::identify;
use fsx_types::{EraId, WorldId};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::path::Path;

/// Complete receipts are kept at least this long after their era is sealed.
pub const SEALED_RETENTION_SECS: i64 = 7 * 86_400;

/// What a prune did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pruned {
    pub era: EraId,
    pub sealed_at: i64,
    pub pruned_at: i64,
    /// Receipts of the era without their bodies.
    pub receipts: i64,
    /// False when the era had already been pruned: nothing changed now.
    pub changed: bool,
    /// The backup that held the dropped bodies; `None` on a repeat.
    pub backup: Option<Manifest>,
}

/// The receipts of one era, as a count and a digest over every stored
/// field, keys included, in sequence order.
#[derive(Debug, PartialEq, Eq)]
struct Contents {
    receipts: i64,
    digest: String,
}

fn failed(context: &'static str) -> impl Fn(rusqlite::Error) -> StorageError {
    move |e| StorageError::failed(context, e)
}

fn contents(conn: &Connection, era: &EraId) -> Result<Contents, StorageError> {
    let mut stmt = conn
        .prepare(
            "SELECT k.actor_kind, k.actor_id, k.resource, k.operation_id, r.command, \
             r.command_version, r.intent, r.status, r.reason, r.result, \
             CAST(r.sequence AS TEXT), CAST(r.completed_at AS TEXT) \
             FROM operation_receipts r JOIN operation_keys k ON k.key_id = r.key_id \
             WHERE r.era_id = ?1 AND r.pruned_at IS NULL ORDER BY r.sequence",
        )
        .map_err(failed("era receipts"))?;
    let mut rows = stmt.query([era.as_str()]).map_err(failed("era receipts"))?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"fsx-era-receipts");
    let mut receipts = 0i64;
    while let Some(row) = rows.next().map_err(failed("era receipts"))? {
        receipts += 1;
        for i in 0..12 {
            match row
                .get::<_, Option<String>>(i)
                .map_err(failed("era receipts"))?
            {
                Some(text) => {
                    ctx.update(&[1]);
                    ctx.update(&(text.len() as u64).to_be_bytes());
                    ctx.update(text.as_bytes());
                }
                None => ctx.update(&[0]),
            }
        }
    }
    let digest = ctx
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(Contents { receipts, digest })
}

/// `(state, sealed_at, pruned_at)` of an era, if the world has it.
type EraRow = (String, Option<i64>, Option<i64>);

fn era_row(conn: &Connection, era: &EraId) -> Result<Option<EraRow>, StorageError> {
    conn.query_row(
        "SELECT state, sealed_at, pruned_at FROM operation_eras WHERE era_id = ?1",
        [era.as_str()],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .optional()
    .map_err(failed("operation era"))
}

/// Check that `file` is a verified backup of `world`, taken after `era`
/// was sealed at `sealed_at`, holding exactly the receipts in `live`.
fn check_backup(
    file: &Path,
    world: &WorldId,
    era: &EraId,
    sealed_at: i64,
    live: &Contents,
) -> Result<Manifest, StorageError> {
    let manifest = verify(file, world)?;
    let image = Connection::open_with_flags(
        file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(failed("backup"))?;
    let held = era_row(&image, era)?;
    if held != Some(("sealed".into(), Some(sealed_at), None)) || manifest.created_at < sealed_at {
        return Err(StorageError::refused(format!(
            "the backup does not hold era {era} as sealed: its recovery point is before the seal; \
             take a new backup and verify it"
        )));
    }
    if contents(&image, era)? != *live {
        return Err(StorageError::refused(format!(
            "the backup does not hold the same receipts of era {era} as this world; \
             take a new backup and verify it"
        )));
    }
    Ok(manifest)
}

/// Prune sealed `era` of `world` at `now`, after checking `backup`. Offline
/// only: the caller holds the world lock.
pub fn prune_era(
    conn: &mut Connection,
    world: &WorldId,
    era: &EraId,
    backup: &Path,
    now: i64,
) -> Result<Pruned, StorageError> {
    let info = identify(conn, world)?;
    if info.era == *era {
        return Err(StorageError::refused(format!(
            "era {era} is the open era; rotate it, then prune it once it has been sealed for seven days"
        )));
    }
    let Some((state, sealed_at, pruned_at)) = era_row(conn, era)? else {
        return Err(StorageError::refused(format!(
            "this world has no era {era}"
        )));
    };
    let sealed_at = sealed_at
        .ok_or_else(|| StorageError::Failed(format!("era {era} is {state} without a seal time")))?;
    if state == "pruned" {
        let receipts = conn
            .query_row(
                "SELECT count(*) FROM operation_receipts WHERE era_id = ?1",
                [era.as_str()],
                |r| r.get(0),
            )
            .map_err(failed("era receipts"))?;
        return Ok(Pruned {
            era: era.clone(),
            sealed_at,
            pruned_at: pruned_at.ok_or_else(|| {
                StorageError::Failed(format!("era {era} is pruned without a prune time"))
            })?,
            receipts,
            changed: false,
            backup: None,
        });
    }
    if state != "sealed" {
        return Err(StorageError::Failed(format!(
            "era {era} has an unexpected state"
        )));
    }
    let due = sealed_at.saturating_add(SEALED_RETENTION_SECS);
    if now < due {
        return Err(StorageError::refused(format!(
            "era {era} was sealed at {sealed_at}; its receipts are kept complete for seven days, \
             so it can be pruned from {due}"
        )));
    }
    let before = contents(conn, era)?;
    let manifest = check_backup(backup, world, era, sealed_at, &before)?;
    let tx = crate::tx::Transaction::immediate(conn).map_err(failed("era prune"))?;
    // Nothing may change between the backup check and the compaction.
    if contents(&tx, era)? != before {
        return Err(StorageError::Failed(format!(
            "era {era} changed during the prune; nothing was pruned"
        )));
    }
    let marked = tx
        .execute(
            "UPDATE operation_eras SET state = 'pruned', pruned_at = ?1 \
             WHERE era_id = ?2 AND state = 'sealed'",
            params![now, era.as_str()],
        )
        .map_err(failed("era prune"))?;
    if marked != 1 {
        return Err(StorageError::Failed(format!(
            "era {era} changed during the prune; nothing was pruned"
        )));
    }
    let compacted = tx
        .execute(
            "UPDATE operation_receipts SET intent = NULL, result = NULL, pruned_at = ?1 \
             WHERE era_id = ?2 AND pruned_at IS NULL",
            params![now, era.as_str()],
        )
        .map_err(failed("receipt compaction"))?;
    if i64::try_from(compacted).ok() != Some(before.receipts) {
        return Err(StorageError::Failed(format!(
            "era {era}: compacted {compacted} receipts, expected {}",
            before.receipts
        )));
    }
    let subject = serde_json::json!({
        "era": era.as_str(),
        "sealedAt": sealed_at,
        "receipts": before.receipts,
        "receiptsDigest": before.digest,
        "backup": {
            "sha256": manifest.sha256,
            "lastSequence": manifest.last_sequence,
            "createdAt": manifest.created_at,
        },
    })
    .to_string();
    tx.execute(
        "INSERT INTO audit_events (sequence, action, subject, at) VALUES (NULL, 'era.pruned', ?1, ?2)",
        params![subject, now],
    )
    .map_err(failed("era prune audit"))?;
    tx.commit().map_err(failed("era prune commit"))?;
    Ok(Pruned {
        era: era.clone(),
        sealed_at,
        pruned_at: now,
        receipts: before.receipts,
        changed: true,
        backup: Some(manifest),
    })
}
