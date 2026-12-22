// SPDX-License-Identifier: GPL-3.0-only
//! Storage failures as executor faults.
//!
//! A failure on a storage condition (disk full, I/O, memory, locking,
//! read-only) becomes a [`Fault::Storage`] naming the condition, so the
//! operator's diagnostics name the failing component; anything else stays
//! an integrity fault, or for a commit an uncertain one. Every fault stops
//! the executor, so the connection is never used again.

use fsx_core::outcome::Fault;

/// A statement's failure: a storage condition (disk full, I/O, memory,
/// locking, read-only) or else an integrity fault. Either stops the
/// executor; the condition names the failing component.
pub(crate) fn integrity(e: rusqlite::Error) -> Fault {
    classify(e, Fault::Integrity)
}

/// A commit's failure: the outcome is unknown either way.
pub(crate) fn commit_fault(e: rusqlite::Error) -> Fault {
    classify(e, |m| Fault::Uncertain(format!("commit: {m}")))
}

pub(crate) fn classify(e: rusqlite::Error, otherwise: impl FnOnce(String) -> Fault) -> Fault {
    use rusqlite::ErrorCode as C;
    let condition = match &e {
        rusqlite::Error::SqliteFailure(f, _) => match f.code {
            C::DiskFull => Some("disk_full"),
            C::SystemIoFailure | C::CannotOpen => Some("io"),
            C::OutOfMemory => Some("memory"),
            C::DatabaseBusy | C::DatabaseLocked => Some("busy"),
            C::ReadOnly => Some("read_only"),
            _ => None,
        },
        _ => None,
    };
    match condition {
        Some(condition) => Fault::Storage {
            condition,
            detail: e.to_string(),
        },
        None => otherwise(e.to_string()),
    }
}
