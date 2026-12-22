// SPDX-License-Identifier: GPL-3.0-only
//! The transaction a storage write runs in: one of its own, or a savepoint
//! inside an open group of commits.
//!
//! While jobs are queued, the executor opens a group: one `BEGIN IMMEDIATE`
//! holding each command in a savepoint of its own. A command that commits
//! releases its savepoint; one that is refused or fails rolls back to it
//! and leaves the others as they were. [`Group::end`] commits them all with
//! one flush, at `synchronous=FULL` like every other commit, and pages that
//! several commands changed are written once.
//!
//! The executor holds every reply and event of the group until then, so
//! nothing a client, script or player sees can be lost. A crash or power
//! loss before that commit undoes the whole group; its commands were never
//! answered and their callers settle them by operation ID.

use crate::fault::{classify, commit_fault};
use fsx_core::outcome::Fault;
use rusqlite::{Connection, Savepoint, TransactionBehavior};
use std::ops::Deref;

/// A write in progress. Dropping it uncommitted undoes it.
#[derive(Debug)]
pub enum Transaction<'c> {
    Own(rusqlite::Transaction<'c>),
    InGroup(Savepoint<'c>),
}

impl Deref for Transaction<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        match self {
            Transaction::Own(tx) => tx,
            Transaction::InGroup(sp) => sp,
        }
    }
}

impl<'c> Transaction<'c> {
    /// `BEGIN IMMEDIATE`, for code that never runs inside a group.
    pub(crate) fn immediate(conn: &'c mut Connection) -> rusqlite::Result<Transaction<'c>> {
        conn.transaction_with_behavior(TransactionBehavior::Immediate)
            .map(Transaction::Own)
    }

    /// Commit. In a group this is durable only once the group ends.
    pub(crate) fn commit(self) -> rusqlite::Result<()> {
        match self {
            Transaction::Own(tx) => {
                tx.commit()?;
                Ok(())
            }
            Transaction::InGroup(sp) => sp.commit(),
        }
    }
}

pub(crate) fn is_busy(e: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked};
    matches!(e, rusqlite::Error::SqliteFailure(f, _) if matches!(f.code, DatabaseBusy | DatabaseLocked))
}

/// Whether a group is open on the executor's connection.
#[derive(Debug, Default)]
pub(crate) struct Group {
    open: bool,
}

impl Group {
    /// Open a group. False if another connection holds the write lock: each
    /// command then reports that for itself.
    pub(crate) fn begin(&mut self, conn: &Connection) -> Result<bool, Fault> {
        match conn.execute_batch("BEGIN IMMEDIATE") {
            Ok(()) => {
                self.open = true;
                Ok(true)
            }
            Err(e) if is_busy(&e) => Ok(false),
            Err(e) => Err(classify(e, Fault::Integrity)),
        }
    }

    /// Commit the group, with its one flush. On an error the outcomes of
    /// its commands are unknown.
    pub(crate) fn end(&mut self, conn: &Connection) -> Result<(), Fault> {
        if !std::mem::take(&mut self.open) {
            return Ok(());
        }
        // SQLite ends the transaction itself after some errors.
        if conn.is_autocommit() {
            return Err(Fault::Uncertain("the group of commits was undone".into()));
        }
        conn.execute_batch("COMMIT").map_err(commit_fault)?;
        Ok(())
    }

    /// The transaction of the next command.
    pub(crate) fn transaction<'c>(
        &self,
        conn: &'c mut Connection,
    ) -> rusqlite::Result<Transaction<'c>> {
        if self.open {
            conn.savepoint().map(Transaction::InGroup)
        } else {
            Transaction::immediate(conn)
        }
    }
}
