// SPDX-License-Identifier: GPL-3.0-only
//! `storage.reserve_mib`.
//!
//! Before a durable command writes a new outcome, the executor's storage
//! measures the space available on the world's volume. Below the reserve
//! plus one write's headroom the command is refused `UNAVAILABLE` before
//! execution, with a storage-reserve reason: nothing is written, and a
//! retry after the operator frees space runs it normally. Lookups, binds of
//! known accounts and duplicates of stored outcomes still work.
//!
//! Free space is the space available to this process, measured the same
//! way on every platform through `fs4`: `statvfs` (`f_bavail` blocks of
//! `f_frsize` bytes) on unix and `GetDiskFreeSpaceExW` (the bytes free to
//! the caller, after any disk quota) on Windows. The standard library has
//! no free-space call, and `fs4` keeps the platform FFI out of this
//! workspace, which forbids `unsafe`. The directory is resolved first, so
//! a link or junction is measured on the volume it points to, and a
//! missing directory fails to measure on Windows as it does on unix.

use fsx_core::outcome::Refusal;
use fsx_types::ErrorCode;
use std::path::{Path, PathBuf};

/// Room left above the reserve for the write being admitted: far more than
/// one command's WAL frames.
pub const WRITE_HEADROOM: u64 = 1024 * 1024;

/// Free space beyond the reserve that writes cannot use up within
/// [`RECHECK`]. While there is more, the volume is measured once per that
/// time instead of before every write: asking costs more than many writes.
/// Nearer to the reserve every write measures again.
pub const ROOMY: u64 = 2 * 1024 * 1024 * 1024;
pub const RECHECK: std::time::Duration = std::time::Duration::from_secs(1);

/// The refusal for a write that would eat into the reserve.
pub const REACHED: &str = "storage reserve reached; nothing was executed";
/// The refusal when free space cannot be measured on a volume that could
/// be measured at startup.
pub const UNMEASURED: &str = "storage free space could not be measured; nothing was executed";

/// The reserve for one world's volume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reserve {
    dir: PathBuf,
    bytes: u64,
}

impl Reserve {
    /// The reserve for the database at `db`: `bytes` must stay free on its
    /// volume.
    pub fn new(db: &Path, bytes: u64) -> Reserve {
        let dir = match db.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        Reserve { dir, bytes }
    }

    /// `storage.reserve_mib` as bytes.
    pub fn from_mib(db: &Path, mib: u32) -> Reserve {
        Reserve::new(db, u64::from(mib) * 1024 * 1024)
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Bytes available to this process on the volume.
    pub fn probe(&self) -> std::io::Result<u64> {
        let dir = std::fs::canonicalize(&self.dir)?;
        fs4::available_space(dir)
    }

    /// The refusal for a new durable write now, if any, and whether there
    /// is far more space than that ([`ROOMY`]).
    pub(crate) fn look(&self) -> (Option<Refusal>, bool) {
        let free = self.probe();
        let roomy = matches!(&free, Ok(free) if *free >= self.bytes.saturating_add(ROOMY));
        (decide(free, self.bytes), roomy)
    }

    /// The refusal for a new durable write now, if any.
    pub fn check(&self) -> Option<Refusal> {
        decide(self.probe(), self.bytes)
    }
}

/// The refusal for a write with `free` bytes measured and `reserve` bytes
/// to keep.
fn decide(free: std::io::Result<u64>, reserve: u64) -> Option<Refusal> {
    match free {
        Ok(free) if free >= reserve.saturating_add(WRITE_HEADROOM) => None,
        Ok(_) => Some(Refusal::new(ErrorCode::Unavailable, REACHED)),
        Err(_) => Some(Refusal::new(ErrorCode::Unavailable, UNMEASURED)),
    }
}
