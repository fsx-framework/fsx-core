// SPDX-License-Identifier: GPL-3.0-only
//! Offline operator grants (`money open`, `groups grant`, `inventory issue`,
//! `shop stock`): each runs together with the definition seeding it depends
//! on, so a refused grant leaves the world exactly as it was.

use crate::StorageError;
use crate::tx::Transaction;
use rusqlite::Connection;

/// Run one offline operator grant and the definition seeding it depends on
/// in a single immediate transaction. `run` returns its value and whether
/// it wrote a business record. Any refusal or failure from `run` rolls the
/// whole transaction back, seeding included, so a refused grant writes
/// nothing. The caller holds the world lock.
pub fn grant<T>(
    conn: &mut Connection,
    run: impl FnOnce(&Transaction<'_>) -> Result<(T, bool), StorageError>,
) -> Result<T, StorageError> {
    let tx =
        Transaction::immediate(conn).map_err(|e| StorageError::failed("offline grant begin", e))?;
    let (value, _) = run(&tx)?;
    tx.commit()
        .map_err(|e| StorageError::failed("offline grant commit", e))?;
    Ok(value)
}
