// SPDX-License-Identifier: GPL-3.0-only
//! The operator's view of a world's characters (`fsx-server characters
//! list`): the IDs the offline grant tools take. Characters are created in
//! game; nothing here creates or changes one.
//!
//! A row carries the character's ID, slot, display name, status, creation
//! time and its account's ID. Account IDs are random tokens minted at the
//! first bind (`acct_` and 128 random bits), never derived from the
//! player's identifier, so they only group one player's characters. The
//! provider identifier itself lives in `account_identifiers` and is never
//! read here.

use crate::StorageError;
use rusqlite::Connection;

/// One character as the operator sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CharacterRow {
    pub character_id: String,
    pub account_id: String,
    pub slot: i64,
    pub display_name: String,
    pub status: String,
    /// Unix seconds.
    pub created_at: i64,
    /// The account's character slots.
    pub account_slots: i64,
}

/// Why an offline tool refuses a character ID the world does not hold.
pub fn unknown(who: &str) -> String {
    format!(
        "no active character {who} in this world; characters are created in game, \
         and `fsx-server characters list --config FILE` shows their IDs"
    )
}

/// Every character of the world, oldest first, then by ID; `everyone` is
/// the number of slots of an account without its own. Read-only.
pub fn list(
    conn: &Connection,
    everyone: fsx_domain::admin::Slots,
) -> Result<Vec<CharacterRow>, StorageError> {
    let read = |e: rusqlite::Error| StorageError::failed("characters", e);
    let mut stmt = conn
        .prepare(
            "SELECT c.character_id, c.account_id, c.slot, c.display_name, c.status, c.created_at, \
             coalesce(s.slots, ?1) FROM characters c \
             LEFT JOIN account_slots s ON s.account_id = c.account_id \
             ORDER BY c.created_at, c.character_id",
        )
        .map_err(read)?;
    let rows = stmt
        .query_map([everyone.get()], |r| {
            Ok(CharacterRow {
                character_id: r.get(0)?,
                account_id: r.get(1)?,
                slot: r.get(2)?,
                display_name: r.get(3)?,
                status: r.get(4)?,
                created_at: r.get(5)?,
                account_slots: r.get(6)?,
            })
        })
        .map_err(read)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(read)?;
    Ok(rows)
}
