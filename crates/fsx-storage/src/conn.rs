// SPDX-License-Identifier: GPL-3.0-only
//! Connections with the reference durability profile, read back before use.

use crate::StorageError;
use rusqlite::{Connection, OpenFlags};
use std::path::Path;

/// Oldest SQLite with the WAL-reset fix: 3.51.3.
pub const MIN_SQLITE: i32 = 3_051_003;
pub const BUSY_TIMEOUT_MS: i64 = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Create the file if absent. Only `init` uses this, on a staging path.
    Create,
    ReadWrite,
    /// Inspection without writes: `check` and snapshot verification.
    ReadOnly,
}

/// Refuse a world whose data directory or database file is missing, or
/// whose data directory the service account cannot read, as an operator
/// action rather than a failure worth a retry. Commands that take the
/// world lock call this first, so a refusal leaves no lock file behind.
pub fn require_world(path: &Path) -> Result<(), StorageError> {
    require_dir(path)?;
    match path.try_exists() {
        Ok(true) => Ok(()),
        Ok(false) => {
            crate::backup::refuse_incomplete_restore(path)?;
            Err(StorageError::refused(format!(
                "world database {} does not exist; run init",
                path.display()
            )))
        }
        Err(e) => Err(StorageError::refused(format!(
            "world database {}: {e}; give the service account access to it",
            path.display()
        ))),
    }
}

/// Refuse a database path whose directory is missing or unreadable.
pub fn require_dir(path: &Path) -> Result<(), StorageError> {
    let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    match std::fs::metadata(dir) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(StorageError::refused(format!(
            "data directory {} is not a directory",
            dir.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(StorageError::refused(format!(
            "data directory {} does not exist; create it with restricted permissions, then run init",
            dir.display()
        ))),
        Err(e) => Err(StorageError::refused(format!(
            "data directory {}: {e}; give the service account access to it",
            dir.display()
        ))),
    }
}

/// Open `path` and prove the durability settings hold on this connection.
pub fn open(path: &Path, access: Access) -> Result<Connection, StorageError> {
    if rusqlite::version_number() < MIN_SQLITE {
        return Err(StorageError::refused(format!(
            "linked SQLite {} is older than 3.51.3",
            rusqlite::version()
        )));
    }
    let mut flags = OpenFlags::SQLITE_OPEN_NO_MUTEX;
    match access {
        Access::Create => {
            flags |= OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        }
        Access::ReadWrite => flags |= OpenFlags::SQLITE_OPEN_READ_WRITE,
        Access::ReadOnly => flags |= OpenFlags::SQLITE_OPEN_READ_ONLY,
    }
    if access != Access::Create {
        require_world(path)?;
    }
    let conn =
        Connection::open_with_flags(path, flags).map_err(|e| StorageError::failed("open", e))?;
    if access == Access::ReadWrite {
        // Prove this is already an FSX world, using reads only, before any
        // setting can change the file. Only init creates worlds.
        refuse_foreign(&conn)?;
    }
    let setup = if access == Access::ReadOnly {
        // The journal mode is a property of the file; read it back below.
        "PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 100;"
    } else {
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL; \
         PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 100;"
    };
    conn.execute_batch(setup)
        .map_err(|e| StorageError::failed("storage settings", e))?;
    crate::unmanaged::prepare(&conn).map_err(|e| StorageError::failed("storage settings", e))?;
    let settings = Settings::read(&conn)?;
    let durable = access == Access::ReadOnly || settings.synchronous == 2;
    if settings.journal_mode != "wal"
        || !durable
        || settings.foreign_keys != 1
        || settings.busy_timeout != BUSY_TIMEOUT_MS
    {
        return Err(StorageError::refused(format!(
            "storage settings did not hold: {settings}"
        )));
    }
    Ok(conn)
}

/// An FSX world is always in WAL mode and has a migration history.
fn refuse_foreign(conn: &Connection) -> Result<(), StorageError> {
    let journal: String = pragma(conn, "journal_mode")?;
    let history: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name = 'schema_migrations'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| StorageError::failed("schema history", e))?;
    if journal != "wal" || history != 1 {
        return Err(StorageError::refused(
            "database is not an FSX world (no WAL journal or migration history); it was not modified",
        ));
    }
    Ok(())
}

/// Effective connection settings, as SQLite reports them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub journal_mode: String,
    pub synchronous: i64,
    pub foreign_keys: i64,
    pub busy_timeout: i64,
}

impl Settings {
    pub fn read(conn: &Connection) -> Result<Settings, StorageError> {
        Ok(Settings {
            journal_mode: pragma(conn, "journal_mode")?,
            synchronous: pragma(conn, "synchronous")?,
            foreign_keys: pragma(conn, "foreign_keys")?,
            busy_timeout: pragma(conn, "busy_timeout")?,
        })
    }
}

impl std::fmt::Display for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "journal_mode={} synchronous={} foreign_keys={} busy_timeout={}",
            self.journal_mode, self.synchronous, self.foreign_keys, self.busy_timeout
        )
    }
}

fn pragma<T: rusqlite::types::FromSql>(conn: &Connection, name: &str) -> Result<T, StorageError> {
    conn.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
        .map_err(|e| StorageError::failed(&format!("PRAGMA {name}"), e))
}
