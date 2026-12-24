// SPDX-License-Identifier: GPL-3.0-only
//! Startup playtime settlement and the operator's offline character restore.

use crate::StorageError;
use fsx_types::{CharacterId, OperatorName};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

/// Settle selections left by an unclean stop only through the prior run's
/// last liveness watermark. An absent watermark is zero, crediting no
/// uncertain time. Returns how many characters were settled.
pub fn settle_playtime(conn: &mut Connection, last_alive_ms: i64) -> Result<usize, StorageError> {
    if last_alive_ms < 0 {
        return Err(StorageError::refused(
            "settlement time must be non-negative",
        ));
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| StorageError::failed("playtime settle begin", e))?;
    let rows: Vec<(String, i64, i64)> = {
        let mut stmt = tx
            .prepare(
                "SELECT character_id, playtime_ms, selected_since_ms \
                 FROM character_playtime WHERE selected_since_ms IS NOT NULL",
            )
            .map_err(|e| StorageError::failed("playtime settle", e))?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(|e| StorageError::failed("playtime settle", e))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| StorageError::failed("playtime settle", e))?
    };
    for (character_id, played, since) in &rows {
        let end = last_alive_ms.max(*since);
        let elapsed = end.saturating_sub(*since);
        let total = played
            .checked_add(elapsed)
            .ok_or_else(|| StorageError::Failed("playtime overflow".into()))?;
        let changed = tx
            .execute(
                "UPDATE character_playtime SET playtime_ms = ?1, selected_since_ms = NULL, \
                 last_played_at_ms = ?2 WHERE character_id = ?3 AND selected_since_ms = ?4",
                params![total, end, character_id, since],
            )
            .map_err(|e| StorageError::failed("playtime settle", e))?;
        if changed != 1 {
            return Err(StorageError::Failed(
                "playtime settle changed unexpected rows".into(),
            ));
        }
    }
    tx.commit()
        .map_err(|e| StorageError::failed("playtime settle commit", e))?;
    Ok(rows.len())
}

/// Outcome of `fsx-server characters restore`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Restored {
    pub character: CharacterId,
    pub slot: u32,
}

/// Restore a soft-deleted character to its original slot if free, otherwise
/// the lowest free slot within its account's slots. Audited as
/// `character.restored` naming `operator`.
pub fn restore_character(
    conn: &mut Connection,
    character: &CharacterId,
    everyone: fsx_domain::admin::Slots,
    operator: &OperatorName,
    now: i64,
) -> Result<Restored, StorageError> {
    crate::offline::grant(conn, |tx| {
        let row: Option<(String, u32, String)> = tx
            .query_row(
                "SELECT account_id, slot, status FROM characters WHERE character_id = ?1",
                [character.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| StorageError::failed("character restore", e))?;
        let Some((account_id, original_slot, status)) = row else {
            return Err(StorageError::refused(crate::characters::unknown(
                character.as_str(),
            )));
        };
        if status == "hidden" {
            return Err(StorageError::refused(
                "that character was deleted for good and cannot be restored",
            ));
        }
        if status != "deleted" {
            return Err(StorageError::refused("that character is already active"));
        }
        let limit = crate::identity_admin::slot_limit(tx, &account_id, everyone)
            .map_err(|e| StorageError::failed("character restore", e))?;
        let used: Vec<u32> = {
            let mut stmt = tx
                .prepare("SELECT slot FROM characters WHERE account_id = ?1 AND status = 'active'")
                .map_err(|e| StorageError::failed("character restore", e))?;
            stmt.query_map([account_id.as_str()], |r| r.get(0))
                .map_err(|e| StorageError::failed("character restore", e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| StorageError::failed("character restore", e))?
        };
        let slot = if original_slot <= limit && !used.contains(&original_slot) {
            original_slot
        } else {
            (1..=limit).find(|s| !used.contains(s)).ok_or_else(|| {
                StorageError::refused("no free character slot remains on that account")
            })?
        };
        let changed = tx
            .execute(
                "UPDATE characters SET status = 'active', deleted_at = NULL, slot = ?1 \
                 WHERE character_id = ?2 AND status = 'deleted'",
                params![slot, character.as_str()],
            )
            .map_err(|e| StorageError::failed("character restore", e))?;
        if changed != 1 {
            return Err(StorageError::Failed(
                "character restore changed unexpected rows".into(),
            ));
        }
        let subject = serde_json::json!({
            "characterId": character.as_str(),
            "slot": slot,
        })
        .to_string();
        tx.execute(
            "INSERT INTO audit_events (sequence, action, subject, at, operator) \
             VALUES (NULL, 'character.restored', ?1, ?2, ?3)",
            params![subject, now, operator.as_str()],
        )
        .map_err(|e| StorageError::failed("character restore audit", e))?;
        Ok((
            Restored {
                character: character.clone(),
                slot,
            },
            true,
        ))
    })
}
