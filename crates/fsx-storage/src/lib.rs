// SPDX-License-Identifier: GPL-3.0-only
//! World storage: one local SQLite database per world, owned by one process
//! through an exclusive lock, opened with verified durability settings and
//! versioned by ordered, immutable, checksummed migrations.

pub mod backup;
mod cached;
pub mod characters;
pub mod conn;
pub mod disk;
pub mod economy;
mod fault;
mod group_reconcile;
pub mod group_seed;
mod groups;
mod groups_ext;
pub mod identity;
pub mod identity_admin;
pub mod identity_ext;
pub mod inventory;
pub mod lock;
pub mod migrate;
pub mod modules;
pub mod money;
pub mod offline;
mod receipts;
pub mod reconcile;
pub mod reserve;
pub mod retention;
pub mod shop;
pub mod status;
pub mod tx;
mod unmanaged;
pub(crate) mod vehicle_register;
pub mod vehicles;
pub mod vehicles_ext;
pub mod world;
mod world_data;

pub use conn::{Access, MIN_SQLITE, open, require_dir, require_world};
pub use identity::SqliteStorage;
pub use lock::WorldLock;
pub use migrate::{CATALOG, Migration, Plan};
/// Re-exported so the server uses exactly this binding and SQLite build.
pub use rusqlite;
pub use world::{WorldInfo, describe, identify, init};

use std::fmt;
use std::path::{Path, PathBuf};

/// A storage failure, split by who must act.
#[derive(Debug, PartialEq, Eq)]
pub enum StorageError {
    /// The operator must change something: wrong world, unknown or newer
    /// schema, missing world, a second owner, an unsupported SQLite build.
    Refused(String),
    /// An I/O or SQLite failure.
    Failed(String),
}

impl StorageError {
    pub(crate) fn refused(msg: impl Into<String>) -> Self {
        StorageError::Refused(msg.into())
    }

    pub(crate) fn failed(context: &str, e: impl fmt::Display) -> Self {
        StorageError::Failed(format!("{context}: {e}"))
    }

    pub fn message(&self) -> &str {
        match self {
            StorageError::Refused(m) | StorageError::Failed(m) => m,
        }
    }
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for StorageError {}

/// `path` with `suffix` appended to its file name, e.g. `world.sqlite3-wal`.
pub fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}
