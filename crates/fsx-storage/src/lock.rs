// SPDX-License-Identifier: GPL-3.0-only
//! Exclusive world ownership. A second process must fail startup even if it
//! could open SQLite. The service and every offline writer take the same
//! lock: an OS file lock on `<database>.lock`, released when the process
//! exits by any path.

use crate::{StorageError, sidecar};
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct WorldLock {
    _file: File,
    path: PathBuf,
}

impl WorldLock {
    /// Take the lock for the world database at `db`, or refuse. A missing
    /// data directory is refused, never created around the lock file.
    pub fn acquire(db: &Path) -> Result<WorldLock, StorageError> {
        crate::require_dir(db)?;
        let path = sidecar(db, ".lock");
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| StorageError::failed(&format!("world lock {}", path.display()), e))?;
        match file.try_lock() {
            Ok(()) => Ok(WorldLock { _file: file, path }),
            Err(TryLockError::WouldBlock) => Err(StorageError::refused(format!(
                "world lock {} is held by another process; only one owner may open a world",
                path.display()
            ))),
            Err(TryLockError::Error(e)) => Err(StorageError::failed(
                &format!("world lock {}", path.display()),
                e,
            )),
        }
    }

    /// Take the lock, retrying for up to `wait`. A real owner holds the lock
    /// for its whole life, so this still refuses a second owner; it only
    /// rides out a momentary probe such as `check`.
    pub fn acquire_within(db: &Path, wait: Duration) -> Result<WorldLock, StorageError> {
        let deadline = Instant::now() + wait;
        loop {
            match WorldLock::acquire(db) {
                Err(StorageError::Refused(_)) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                other => return other,
            }
        }
    }

    /// Advisory: whether a process owned the world at the moment of the call.
    /// Opens the lock file read-only and probes with a shared lock, so it
    /// never creates a file and never blocks. A missing lock file means no
    /// owner. The answer can be stale as soon as it returns.
    pub fn is_held(db: &Path) -> Result<bool, StorageError> {
        let path = sidecar(db, ".lock");
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                return Err(StorageError::failed(
                    &format!("world lock {}", path.display()),
                    e,
                ));
            }
        };
        match file.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(e)) => Err(StorageError::failed(
                &format!("world lock {}", path.display()),
                e,
            )),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}
