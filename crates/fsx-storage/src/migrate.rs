// SPDX-License-Identifier: GPL-3.0-only
//! Ordered, immutable, checksummed migrations.
//!
//! Each migration and its `schema_migrations` row commit in one transaction,
//! so a step is either applied whole or not at all. Opening refuses a
//! database whose history is unknown, modified, out of order or newer than
//! this build. Applying requires the world lock and a verified snapshot;
//! [`upgrade`] is that procedure, shared by `migrate --apply` and a staging
//! restore of an older backup.

use crate::conn::{Access, open};
use crate::world::{WorldInfo, describe, identify};
use crate::{StorageError, sidecar};
use fsx_types::WorldId;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct Migration {
    pub version: u32,
    pub name: &'static str,
    pub sql: &'static str,
    /// The step rebuilds a table that other tables reference, which SQLite
    /// cannot alter in place. It runs with foreign key enforcement off, as
    /// SQLite's documented rebuild procedure requires, and must leave
    /// `foreign_key_check` empty before it commits.
    pub rebuilds: bool,
}

/// Every migration this build knows, in strictly increasing version order.
/// Module numbers are reserved (see `modules.rs`), so a build may skip a
/// number it does not carry; a world's history must equal a prefix of this
/// list. Never edit an entry once it has shipped; add a new one.
pub const CATALOG: &[Migration] = &[
    Migration {
        version: 1,
        name: "kernel",
        sql: include_str!("../migrations/0001_kernel.sql"),
        rebuilds: false,
    },
    Migration {
        version: 2,
        name: "identity",
        sql: include_str!("../migrations/0002_identity.sql"),
        rebuilds: false,
    },
    Migration {
        version: 3,
        name: "groups",
        sql: include_str!("../migrations/0003_groups.sql"),
        rebuilds: false,
    },
    Migration {
        version: 4,
        name: "economy",
        sql: include_str!("../migrations/0004_economy.sql"),
        rebuilds: false,
    },
    Migration {
        version: 5,
        name: "inventory",
        sql: include_str!("../migrations/0005_inventory.sql"),
        rebuilds: false,
    },
    Migration {
        version: 6,
        name: "shop",
        sql: include_str!("../migrations/0006_shop.sql"),
        rebuilds: false,
    },
    Migration {
        version: 7,
        name: "retention",
        sql: include_str!("../migrations/0007_retention.sql"),
        rebuilds: true,
    },
    Migration {
        version: 8,
        name: "operators",
        sql: include_str!("../migrations/0008_operators.sql"),
        rebuilds: false,
    },
    Migration {
        version: 9,
        name: "containers",
        sql: include_str!("../migrations/0009_containers.sql"),
        rebuilds: true,
    },
    // The status module's step. Its number lives only here: renumbering it
    // is renaming the file and changing `STATUS_MIGRATION` with this path.
    Migration {
        version: STATUS_MIGRATION,
        name: "status",
        sql: include_str!("../migrations/0010_status.sql"),
        rebuilds: false,
    },
    // The identity extensions. Their number lives only here:
    // renumbering is renaming the file and changing
    // `IDENTITY_EXT_MIGRATION` with this path.
    Migration {
        version: IDENTITY_EXT_MIGRATION,
        name: "identity_ext",
        sql: include_str!("../migrations/0011_identity_ext.sql"),
        rebuilds: true,
    },
    // Unique items and vehicles. Its number lives only here:
    // renumbering it is renaming the file and changing
    // `ITEMS_VEHICLES_MIGRATION` with this path.
    Migration {
        version: ITEMS_VEHICLES_MIGRATION,
        name: "items_vehicles",
        sql: include_str!("../migrations/0012_items_vehicles.sql"),
        rebuilds: true,
    },
    // The economy extension's step. Its number lives only here and in the
    // file name: renumbering it is renaming the file and changing
    // `ECONOMY_EXT_MIGRATION` with this path.
    Migration {
        version: ECONOMY_EXT_MIGRATION,
        name: "money",
        sql: include_str!("../migrations/0013_money.sql"),
        rebuilds: true,
    },
    // The world data store and group types. Its number lives only here and in
    // the file name: renumbering it is renaming the file and changing
    // `WORLD_GROUPS_MIGRATION` with this path.
    Migration {
        version: WORLD_GROUPS_MIGRATION,
        name: "world_groups",
        sql: include_str!("../migrations/0014_world_groups.sql"),
        rebuilds: true,
    },
    // Licences, anti-cheat bans, token matching and identity admin. Its number lives only here and in the file name:
    // renumbering it is renaming the file and changing
    // `IDENTITY_ADMIN_MIGRATION` with this path.
    Migration {
        version: IDENTITY_ADMIN_MIGRATION,
        name: "identity_admin",
        sql: include_str!("../migrations/0015_identity_admin.sql"),
        rebuilds: true,
    },
    // Economy, inventory and vehicle extensions. Its number lives only here
    // and in the file name: renumbering it is renaming the file and changing
    // `ECONOMY_INVENTORY_EXT_MIGRATION` with this path.
    Migration {
        version: ECONOMY_INVENTORY_EXT_MIGRATION,
        name: "economy_inventory_ext",
        sql: include_str!("../migrations/0016_economy_inventory_ext.sql"),
        rebuilds: true,
    },
    // Resource-issued invoices. Its number lives only here and in the file
    // name: renumbering it is renaming the file and changing
    // `RESOURCE_INVOICES_MIGRATION` with this path.
    Migration {
        version: RESOURCE_INVOICES_MIGRATION,
        name: "resource_invoices",
        sql: include_str!("../migrations/0017_resource_invoices.sql"),
        rebuilds: true,
    },
];

/// The schema version of the status module's migration. Parallel module work
/// may claim a number first; this constant and the file name above are the
/// only places that hold it.
pub const STATUS_MIGRATION: u32 = 10;

/// The schema version of the identity extensions: profiles, numbers, soft
/// deletion, playtime, the data store, session state and bans. Provisional
/// until merged; this constant and the file name above are the only places
/// that hold it.
pub const IDENTITY_EXT_MIGRATION: u32 = 11;

/// The schema version of unique items, vehicles and grant budgets.
/// Provisional: parallel work may claim a number first; this constant and the
/// file name above are the only places that hold it.
pub const ITEMS_VEHICLES_MIGRATION: u32 = 12;

/// The schema version of the economy extension's migration. Provisional:
/// parallel module work may claim a number first; this constant and the file
/// name above are the only places that hold it.
pub const ECONOMY_EXT_MIGRATION: u32 = 13;

/// The schema version of the world data store and group types. Provisional:
/// parallel work may claim a number first; this constant and the file name
/// above are the only places that hold it.
pub const WORLD_GROUPS_MIGRATION: u32 = 14;

/// The schema version of licences, anti-cheat bans, token matching and
/// identity admin. Provisional: parallel work may claim a number first; this
/// constant and the file name above are the only places that hold it.
pub const IDENTITY_ADMIN_MIGRATION: u32 = 15;

/// The schema version of joint accounts, payroll pauses, runtime stashes,
/// bag limits and the vehicle record operations. Provisional: parallel work
/// may claim a number first; this constant and the file name above are the
/// only places that hold it.
pub const ECONOMY_INVENTORY_EXT_MIGRATION: u32 = 16;

/// The schema version of resource-issued invoices. It applies after 16, which
/// leaves `invoices` untouched; this constant and the file name above are the
/// only places that hold it.
pub const RESOURCE_INVOICES_MIGRATION: u32 = 17;

/// The schema version this build reads and writes.
pub fn head() -> u32 {
    CATALOG.last().map_or(0, |m| m.version)
}

/// The catalog entry for `version`, if this build carries it.
pub fn migration(version: u32) -> Option<&'static Migration> {
    CATALOG.iter().find(|m| m.version == version)
}

/// Same as [`migration`].
pub fn find(version: u32) -> Option<&'static Migration> {
    migration(version)
}

impl Migration {
    /// SHA-256 over version, name and SQL, with line endings normalized so a
    /// Windows checkout yields the same digest.
    pub fn checksum(&self) -> String {
        let sql = self.sql.replace("\r\n", "\n");
        let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
        for part in [
            "fsx-migration".as_bytes(),
            self.version.to_string().as_bytes(),
            self.name.as_bytes(),
            sql.as_bytes(),
        ] {
            ctx.update(&(part.len() as u64).to_be_bytes());
            ctx.update(part);
        }
        ctx.finish()
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

const BOOTSTRAP: &str = "CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY CHECK (version > 0),
    name TEXT NOT NULL,
    checksum TEXT NOT NULL CHECK (length(checksum) = 64),
    applied_at INTEGER NOT NULL
) STRICT;";

/// The current version and the migrations still to apply.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    pub current: u32,
    pub head: u32,
    pub pending: Vec<u32>,
}

impl Plan {
    pub fn is_current(&self) -> bool {
        self.pending.is_empty()
    }
}

/// Read and verify the applied history against the catalog.
pub fn plan(conn: &Connection) -> Result<Plan, StorageError> {
    let has_history: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'schema_migrations'",
            [],
            |_| Ok(true),
        )
        .optional()
        .map_err(|e| StorageError::failed("schema history", e))?
        .unwrap_or(false);
    if !has_history {
        let tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| StorageError::failed("schema history", e))?;
        if tables > 0 {
            return Err(StorageError::refused(
                "database has tables but no FSX migration history; it is not an FSX world",
            ));
        }
        return Ok(Plan {
            current: 0,
            head: head(),
            pending: CATALOG.iter().map(|m| m.version).collect(),
        });
    }
    let mut stmt = conn
        .prepare("SELECT version, name, checksum FROM schema_migrations ORDER BY version")
        .map_err(|e| StorageError::failed("schema history", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| StorageError::failed("schema history", e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| StorageError::failed("schema history", e))?;
    let mut current = 0u32;
    for (i, (version, name, checksum)) in rows.into_iter().enumerate() {
        if version > i64::from(head()) {
            return Err(StorageError::refused(format!(
                "schema version {version} is newer than this build supports ({}); use a matching release",
                head()
            )));
        }
        // The applied history is a prefix of the catalog, in order.
        let Some(known) = CATALOG.get(i).filter(|m| i64::from(m.version) == version) else {
            let expected = CATALOG.get(i).map_or(0, |m| m.version);
            return Err(StorageError::refused(format!(
                "schema history is not contiguous: found version {version} where {expected} was expected"
            )));
        };
        if name != known.name || checksum != known.checksum() {
            return Err(StorageError::refused(format!(
                "applied migration {version} ({name}) does not match this build's catalog"
            )));
        }
        current = known.version;
    }
    Ok(Plan {
        current,
        head: head(),
        pending: CATALOG
            .iter()
            .filter(|m| m.version > current)
            .map(|m| m.version)
            .collect(),
    })
}

/// Apply every pending migration, each in its own immediate transaction.
/// The caller holds the world lock. Returns the versions applied.
pub fn apply(conn: &mut Connection, now: i64) -> Result<Vec<u32>, StorageError> {
    apply_to(conn, head(), now)
}

/// Apply the pending migrations up to and including `last`, each in its own
/// immediate transaction: the schema an older build would have left. The
/// caller holds the world lock. Returns the versions applied.
pub fn apply_to(conn: &mut Connection, last: u32, now: i64) -> Result<Vec<u32>, StorageError> {
    let plan = plan(conn)?;
    let mut applied = Vec::new();
    for version in plan.pending.into_iter().filter(|v| *v <= last) {
        let m = migration(version).ok_or_else(|| {
            StorageError::Failed(format!("migration {version} is not in the catalog"))
        })?;
        apply_step(conn, m, now)?;
        applied.push(version);
    }
    Ok(applied)
}

/// Apply one migration and its history row in one immediate transaction.
/// A rebuild runs with foreign keys off (they cannot change inside a
/// transaction), proves `foreign_key_check` empty before commit and turns
/// enforcement back on whatever the outcome.
pub(crate) fn apply_step(
    conn: &mut Connection,
    m: &Migration,
    now: i64,
) -> Result<(), StorageError> {
    if !m.rebuilds {
        apply_in_transaction(conn, m, now)?;
        return Ok(());
    }
    foreign_keys(conn, false)?;
    let applied = apply_in_transaction(conn, m, now);
    let restored = foreign_keys(conn, true);
    applied.and(restored)
}

fn apply_in_transaction(
    conn: &mut Connection,
    m: &Migration,
    now: i64,
) -> Result<(), StorageError> {
    let version = m.version;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| StorageError::failed("migration begin", e))?;
    tx.execute_batch(BOOTSTRAP)
        .map_err(|e| StorageError::failed("schema history", e))?;
    tx.execute_batch(m.sql)
        .map_err(|e| StorageError::failed(&format!("migration {version} ({})", m.name), e))?;
    if m.rebuilds {
        let dangling: Option<String> = tx
            .query_row("PRAGMA foreign_key_check", [], |r| r.get(0))
            .optional()
            .map_err(|e| StorageError::failed("foreign key check", e))?;
        if let Some(table) = dangling {
            return Err(StorageError::Failed(format!(
                "migration {version} ({}) left a dangling reference in {table}",
                m.name
            )));
        }
    }
    let inserted = tx
        .execute(
            "INSERT INTO schema_migrations (version, name, checksum, applied_at) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![m.version, m.name, m.checksum(), now],
        )
        .map_err(|e| StorageError::failed("schema history", e))?;
    if inserted != 1 {
        return Err(StorageError::Failed(
            "schema history row not written".into(),
        ));
    }
    // Every statement of the step, a rebuild included, has run: the most
    // that an interruption could ever leave half done.
    tx.commit()
        .map_err(|e| StorageError::failed(&format!("migration {version} commit"), e))
}

/// Set foreign key enforcement and read it back.
fn foreign_keys(conn: &Connection, on: bool) -> Result<(), StorageError> {
    let want = i64::from(on);
    conn.execute_batch(&format!("PRAGMA foreign_keys = {want};"))
        .map_err(|e| StorageError::failed("foreign key setting", e))?;
    let got: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
        .map_err(|e| StorageError::failed("foreign key setting", e))?;
    if got != want {
        return Err(StorageError::Failed(format!(
            "foreign key enforcement did not change to {want}"
        )));
    }
    Ok(())
}

/// Copy the open database to `dest` with the online backup API, make the
/// copy one standalone file, then verify it on its own: integrity, foreign
/// keys and the same schema history. Refuses to overwrite an existing file.
pub fn snapshot(conn: &Connection, dest: &Path) -> Result<Plan, StorageError> {
    let claimed = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(dest);
    match claimed {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(StorageError::refused(format!(
                "snapshot {} already exists",
                dest.display()
            )));
        }
        Err(e) => return Err(StorageError::failed("snapshot", e)),
    }
    let result = plan(conn).and_then(|source_plan| copy_and_verify(conn, dest, &source_plan));
    if result.is_err() {
        // Never leave a partial or unverified snapshot that looks usable.
        for file in [
            dest.to_path_buf(),
            sidecar(dest, "-wal"),
            sidecar(dest, "-shm"),
            sidecar(dest, "-journal"),
        ] {
            let _ = std::fs::remove_file(file);
        }
    }
    result
}

fn copy_and_verify(
    conn: &Connection,
    dest: &Path,
    source_plan: &Plan,
) -> Result<Plan, StorageError> {
    {
        let mut out = Connection::open(dest).map_err(|e| StorageError::failed("snapshot", e))?;
        {
            let backup = rusqlite::backup::Backup::new(conn, &mut out)
                .map_err(|e| StorageError::failed("snapshot", e))?;
            backup
                .run_to_completion(256, std::time::Duration::ZERO, None)
                .map_err(|e| StorageError::failed("snapshot", e))?;
        }
        standalone(&out, "snapshot")?;
    }
    // Windows flushes only a handle opened for writing.
    std::fs::File::options()
        .write(true)
        .open(dest)
        .and_then(|f| f.sync_all())
        .map_err(|e| StorageError::failed("snapshot sync", e))?;
    crate::world::sync_dir(dest)?;
    let copy_plan = {
        let copy = read_only(dest)?;
        verify_integrity(&copy)?;
        plan(&copy)?
    };
    if copy_plan != *source_plan {
        return Err(StorageError::Failed(format!(
            "snapshot {} has schema {} but the source has {}",
            dest.display(),
            copy_plan.current,
            source_plan.current
        )));
    }
    drop_empty_sidecars(dest)?;
    Ok(copy_plan)
}

/// Switch a copied image out of WAL mode, folding any WAL content into the
/// file, so it is one self-contained file that never reopens in WAL mode
/// and carries no `-wal` or `-shm` beside it.
pub(crate) fn standalone(out: &Connection, context: &str) -> Result<(), StorageError> {
    let mode: String = out
        .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
        .map_err(|e| StorageError::failed(context, e))?;
    if mode != "delete" {
        return Err(StorageError::Failed(format!(
            "{context}: the journal mode did not change"
        )));
    }
    Ok(())
}

/// A read-only connection to a standalone image, without the live-world
/// settings: it creates no journal or shared-memory file.
pub(crate) fn read_only(path: &Path) -> Result<Connection, StorageError> {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| StorageError::failed("open image", e))
}

/// Remove journal and shared-memory files that hold nothing beside a
/// standalone image. A non-empty WAL or journal is never removed: it is
/// reported, because the image would then depend on it.
pub(crate) fn drop_empty_sidecars(image: &Path) -> Result<(), StorageError> {
    for suffix in ["-wal", "-journal"] {
        let side = sidecar(image, suffix);
        match std::fs::metadata(&side) {
            Ok(m) if m.len() == 0 => {
                std::fs::remove_file(&side).map_err(|e| StorageError::failed("sidecar", e))?;
            }
            Ok(_) => {
                return Err(StorageError::Failed(format!(
                    "{} is not empty; the image is not standalone",
                    side.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(StorageError::failed("sidecar", e)),
        }
    }
    // Shared memory indexes a WAL; with no WAL left it holds nothing.
    let shm = sidecar(image, "-shm");
    if shm.exists() {
        std::fs::remove_file(&shm).map_err(|e| StorageError::failed("sidecar", e))?;
    }
    Ok(())
}

/// `PRAGMA integrity_check` must say `ok` and `foreign_key_check` must be empty.
pub fn verify_integrity(conn: &Connection) -> Result<(), StorageError> {
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .map_err(|e| StorageError::failed("integrity check", e))?;
    if integrity != "ok" {
        return Err(StorageError::Failed(
            "integrity check did not return ok".into(),
        ));
    }
    let dangling: Option<String> = conn
        .query_row("PRAGMA foreign_key_check", [], |r| r.get(0))
        .optional()
        .map_err(|e| StorageError::failed("foreign key check", e))?;
    if let Some(table) = dangling {
        return Err(StorageError::Failed(format!(
            "foreign key check found a dangling reference in {table}"
        )));
    }
    Ok(())
}

/// Where the pre-migration snapshot for `db` goes:
/// `<db>.pre-v<next>-<unix ms>-<nn>.snapshot`, the first such name not in
/// use. Names sort by time, then by the counter.
pub fn snapshot_path(db: &Path, from: u32, now_ms: i64) -> PathBuf {
    let name = |n: u32| {
        sidecar(
            db,
            &format!(".pre-v{}-{}.snapshot", from + 1, stamp(now_ms, n)),
        )
    };
    (0..MAX_SAME_STAMP)
        .map(name)
        .find(|p| !p.exists())
        .unwrap_or_else(|| name(MAX_SAME_STAMP))
}

/// Names claimed within one millisecond before giving up.
pub(crate) const MAX_SAME_STAMP: u32 = 100;

/// `<unix ms, 13 digits>-<nn>`: sortable by time, then by counter, until
/// the year 2286.
pub(crate) fn stamp(now_ms: i64, n: u32) -> String {
    format!("{:013}-{n:02}", now_ms.max(0))
}

/// What a forward migration did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upgraded {
    pub from: u32,
    pub applied: Vec<u32>,
    /// The verified, standalone pre-migration snapshot. Its manifest sits
    /// beside it, so it verifies and restores like a backup.
    pub snapshot: PathBuf,
    pub info: WorldInfo,
}

/// The offline upgrade behind `migrate --apply`, also run by a staging
/// restore of an older image: check that `conn` holds world `world` at a
/// known schema, take a verified standalone snapshot named after `name`,
/// apply each pending step in its own transaction, then reopen `db` and
/// verify identity, schema, integrity and foreign keys. Returns the
/// reopened connection. The caller holds the world lock or owns a private
/// staging file.
pub fn upgrade(
    conn: Connection,
    db: &Path,
    name: &Path,
    world: &WorldId,
    now_ms: i64,
) -> Result<(Upgraded, Connection), StorageError> {
    let before = describe(&conn, world)?;
    let snapshot_file = snapshot_path(name, before.schema, now_ms);
    snapshot(&conn, &snapshot_file)?;
    crate::backup::manifest_snapshot(&snapshot_file, &before, now_ms.div_euclid(1000))?;
    let mut conn = conn;
    let applied = apply(&mut conn, now_ms.div_euclid(1000))?;
    conn.close()
        .map_err(|(_, e)| StorageError::failed("migration close", e))?;
    let reopened = open(db, Access::ReadWrite)?;
    let info = identify(&reopened, world)?;
    verify_integrity(&reopened)?;
    Ok((
        Upgraded {
            from: before.schema,
            applied,
            snapshot: snapshot_file,
            info,
        },
        reopened,
    ))
}
