// SPDX-License-Identifier: GPL-3.0-only
//! World creation and identification.

use crate::conn::{Access, open};
use crate::migrate::{self, plan};
use crate::{StorageError, sidecar};
use fsx_types::{EraId, WorldId};
use rusqlite::Connection;
use std::path::Path;

/// Identity and state of an opened world.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorldInfo {
    pub world: WorldId,
    pub era: EraId,
    pub schema: u32,
    pub last_sequence: i64,
}

/// Create an absent world with the full schema and its first open era.
///
/// Builds in a staging file and renames it into place only when complete, so
/// an interrupted init never leaves a partial world. Refuses to overwrite an
/// existing world. The caller holds the world lock for `path`.
pub fn init(
    path: &Path,
    world: &WorldId,
    era: &EraId,
    now: i64,
) -> Result<WorldInfo, StorageError> {
    if path.exists() {
        return Err(StorageError::refused(format!(
            "{} already exists; refusing to overwrite a world",
            path.display()
        )));
    }
    // A world half restored into this path is evidence, never a place for a
    // new world.
    crate::backup::refuse_incomplete_restore(path)?;
    // A WAL or journal left by a deleted world could be replayed into the new
    // one. Keep it as evidence and let the operator move it away.
    for suffix in ["-wal", "-shm", "-journal"] {
        let stale = sidecar(path, suffix);
        if stale.exists() {
            return Err(StorageError::refused(format!(
                "{} is left over from an earlier database; move it away before init",
                stale.display()
            )));
        }
    }
    let staging = sidecar(path, ".init");
    for leftover in [
        staging.clone(),
        sidecar(&staging, "-wal"),
        sidecar(&staging, "-shm"),
    ] {
        if leftover.exists() {
            std::fs::remove_file(&leftover)
                .map_err(|e| StorageError::failed(&format!("init: {}", leftover.display()), e))?;
        }
    }
    let mut conn = open(&staging, Access::Create)?;
    migrate::apply(&mut conn, now)?;
    let tx = conn
        .transaction()
        .map_err(|e| StorageError::failed("init", e))?;
    tx.execute(
        "INSERT INTO world (singleton, world_id, created_at, last_sequence) VALUES (1, ?1, ?2, 0)",
        rusqlite::params![world.as_str(), now],
    )
    .map_err(|e| StorageError::failed("init world", e))?;
    tx.execute(
        "INSERT INTO operation_eras (era_id, state, opened_at) VALUES (?1, 'open', ?2)",
        rusqlite::params![era.as_str(), now],
    )
    .map_err(|e| StorageError::failed("init era", e))?;
    tx.commit()
        .map_err(|e| StorageError::failed("init commit", e))?;
    let info = identify(&conn, world)?;
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .map_err(|e| StorageError::failed("init checkpoint", e))?;
    conn.close()
        .map_err(|(_, e)| StorageError::failed("init close", e))?;
    if sidecar(&staging, "-wal").exists() {
        return Err(StorageError::Failed(
            "init: WAL file remained after checkpoint".into(),
        ));
    }
    // The world lock and the existence check above keep another FSX writer
    // away; std has no portable no-replace rename.
    std::fs::rename(&staging, path).map_err(|e| StorageError::failed("init rename", e))?;
    sync_dir(path)?;
    Ok(info)
}

/// Check the stored world name against `expected` and return the last
/// durable sequence. A stored name is printed only if it is a valid world
/// name, so a crafted file cannot put arbitrary text into diagnostics.
pub fn check_world(conn: &Connection, expected: &WorldId) -> Result<i64, StorageError> {
    let (world, last_sequence): (String, i64) = conn
        .query_row(
            "SELECT world_id, last_sequence FROM world WHERE singleton = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| StorageError::failed("world identity", e))?;
    if world != expected.as_str() {
        let stored = match WorldId::parse(&world) {
            Ok(w) => format!("world {w}"),
            Err(_) => "an unrecognized world".to_owned(),
        };
        return Err(StorageError::refused(format!(
            "database belongs to {stored}, not {expected}"
        )));
    }
    Ok(last_sequence)
}

/// Make a rename durable: on Unix, fsync the containing directory.
pub(crate) fn sync_dir(path: &Path) -> Result<(), StorageError> {
    #[cfg(unix)]
    {
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| StorageError::failed("directory sync", e))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Check that `conn` holds world `expected` at this build's schema with
/// exactly one open era. A world behind the build must be migrated first.
pub fn identify(conn: &Connection, expected: &WorldId) -> Result<WorldInfo, StorageError> {
    let plan = plan(conn)?;
    if plan.current != 0 && !plan.is_current() {
        return Err(StorageError::refused(format!(
            "world schema is version {}, this build needs {}; run migrate --apply",
            plan.current, plan.head
        )));
    }
    describe(conn, expected)
}

/// Identity and state of world `expected` at any schema this build knows,
/// current or older, with exactly one open era: what a backup, its
/// verification, a staging restore and `status` read before any migration.
/// An unknown, modified or newer history is refused.
pub fn describe(conn: &Connection, expected: &WorldId) -> Result<WorldInfo, StorageError> {
    let plan = plan(conn)?;
    if plan.current == 0 {
        return Err(StorageError::refused(
            "database holds no FSX world; run init",
        ));
    }
    let last_sequence = check_world(conn, expected)?;
    let mut stmt = conn
        .prepare("SELECT era_id FROM operation_eras WHERE state = 'open'")
        .map_err(|e| StorageError::failed("operation era", e))?;
    let open_eras: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .map_err(|e| StorageError::failed("operation era", e))?
        .collect::<Result<_, _>>()
        .map_err(|e| StorageError::failed("operation era", e))?;
    let [era] = open_eras.as_slice() else {
        return Err(StorageError::Failed(format!(
            "world has {} open operation eras; exactly one is required",
            open_eras.len()
        )));
    };
    let era = EraId::parse(era)
        .map_err(|e| StorageError::Failed(format!("stored operation era: {e}")))?;
    Ok(WorldInfo {
        world: expected.clone(),
        era,
        schema: plan.current,
        last_sequence,
    })
}

/// What an era rotation sealed and opened, and its recovery point.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rotation {
    pub sealed: EraId,
    pub opened: EraId,
    /// The last durable sequence at the rotation.
    pub last_sequence: i64,
}

/// Seal the open operation era and open `fresh` in one transaction. Offline
/// only: the caller holds the world lock, and the next start hands adapters
/// the new era in `welcome`. Receipts stay readable; an unseen ID from the
/// sealed era can never execute and is answered `HISTORY_UNAVAILABLE`.
pub fn rotate_era(
    conn: &mut Connection,
    world: &WorldId,
    fresh: &EraId,
    now: i64,
) -> Result<Rotation, StorageError> {
    let before = identify(conn, world)?;
    let tx = crate::tx::Transaction::immediate(conn)
        .map_err(|e| StorageError::failed("era rotate", e))?;
    let sealed = tx
        .execute(
            "UPDATE operation_eras SET state = 'sealed', sealed_at = ?1 \
             WHERE state = 'open' AND era_id = ?2",
            rusqlite::params![now, before.era.as_str()],
        )
        .map_err(|e| StorageError::failed("era seal", e))?;
    if sealed != 1 {
        return Err(StorageError::Failed(
            "era rotate: the open era changed during rotation".into(),
        ));
    }
    tx.execute(
        "INSERT INTO operation_eras (era_id, state, opened_at) VALUES (?1, 'open', ?2)",
        rusqlite::params![fresh.as_str(), now],
    )
    .map_err(|e| StorageError::failed("era open", e))?;
    let subject = format!(
        "{{\"sealed\":\"{}\",\"opened\":\"{}\",\"lastSequence\":{}}}",
        before.era.as_str(),
        fresh.as_str(),
        before.last_sequence
    );
    tx.execute(
        "INSERT INTO audit_events (sequence, action, subject, at) VALUES (NULL, 'era.rotated', ?1, ?2)",
        rusqlite::params![subject, now],
    )
    .map_err(|e| StorageError::failed("era audit", e))?;
    tx.commit()
        .map_err(|e| StorageError::failed("era rotate commit", e))?;
    let after = identify(conn, world)?;
    if after.era != *fresh {
        return Err(StorageError::Failed(
            "era rotate: the new era is not the open one".into(),
        ));
    }
    Ok(Rotation {
        sealed: before.era,
        opened: after.era,
        last_sequence: after.last_sequence,
    })
}
