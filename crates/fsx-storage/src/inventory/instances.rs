// SPDX-License-Identifier: GPL-3.0-only
//! Unique item instances: minting, ending and metadata rows.
//!
//! An instance ID is derived from the issuing operation's permanent key and
//! the unit's index: SHA-256 over both, as `inst_` and 32 hex digits. The
//! operation ID carries 128 random bits, so IDs are unpredictable, and a
//! retry of the same operation answers its stored receipt before minting
//! anything. The primary key refuses a collision as an integrity fault.

use crate::cached::Cached;
use crate::identity::{expect_one, integrity};
use crate::tx::Transaction;
use fsx_core::outcome::Fault;
use fsx_domain::inventory::ItemId;
use fsx_domain::items::{ItemInstanceId, Metadata};
use rusqlite::{Connection, OptionalExtension, params};

/// The `n`th instance minted under `seed`: an operation's scoped key, or an
/// operator grant's key.
pub(crate) fn mint(seed: &str, n: u32) -> ItemInstanceId {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for part in ["fsx-instance", seed, &n.to_string()] {
        ctx.update(&(part.len() as u64).to_be_bytes());
        ctx.update(part.as_bytes());
    }
    let digest = ctx.finish();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest.as_ref()[..16]);
    ItemInstanceId::from_bits(u128::from_be_bytes(bytes))
}

/// `count` instances under `seed`.
pub(crate) fn mint_all(seed: &str, count: u32) -> Vec<ItemInstanceId> {
    (0..count).map(|n| mint(seed, n)).collect()
}

/// The seed of an operation's scoped key.
pub(crate) fn seed(kind: &str, actor: &str, resource: &str, operation: &str) -> String {
    format!("{kind}\u{0}{actor}\u{0}{resource}\u{0}{operation}")
}

/// Create live instances of `item` with `metadata`, issued by `key_id`.
pub(crate) fn create(
    tx: &Transaction<'_>,
    instances: &[ItemInstanceId],
    item: &ItemId,
    metadata: &Metadata,
    key_id: i64,
) -> Result<(), Fault> {
    for i in instances {
        expect_one(tx.execute_cached(
            "INSERT INTO item_instances (instance_id, item_id, metadata, issued_key_id) \
             VALUES (?1, ?2, ?3, ?4)",
            params![i.as_str(), item.as_str(), metadata.as_str(), key_id],
        ))?;
    }
    Ok(())
}

/// End instances that a removal took out of every stack.
pub(crate) fn end(
    tx: &Transaction<'_>,
    instances: &[ItemInstanceId],
    key_id: i64,
) -> Result<(), Fault> {
    for i in instances {
        expect_one(tx.execute_cached(
            "UPDATE item_instances SET removed_key_id = ?1 \
             WHERE instance_id = ?2 AND removed_key_id IS NULL",
            params![key_id, i.as_str()],
        ))?;
    }
    Ok(())
}

/// A live or ended instance's metadata.
pub(crate) fn metadata(conn: &Connection, instance: &ItemInstanceId) -> Result<Metadata, Fault> {
    let text: Option<String> = conn
        .query_row_cached(
            "SELECT metadata FROM item_instances WHERE instance_id = ?1",
            [instance.as_str()],
            |r| r.get(0),
        )
        .optional()
        .map_err(integrity)?;
    let text = text.ok_or_else(|| Fault::Integrity("a stack names a missing instance".into()))?;
    Metadata::parse(&text)
        .map_err(|_| Fault::Integrity("stored instance metadata is invalid".into()))
}

/// Replace a live instance's metadata and journal the change against the
/// container that holds it.
pub(crate) fn set(
    tx: &Transaction<'_>,
    instance: &ItemInstanceId,
    metadata: &Metadata,
    container: i64,
    key_id: i64,
) -> Result<(), Fault> {
    expect_one(tx.execute_cached(
        "UPDATE item_instances SET metadata = ?1 WHERE instance_id = ?2 AND removed_key_id IS NULL",
        params![metadata.as_str(), instance.as_str()],
    ))?;
    expect_one(tx.execute_cached(
        "INSERT INTO instance_changes (key_id, instance_id, container_id, metadata) \
         VALUES (?1, ?2, ?3, ?4)",
        params![key_id, instance.as_str(), container, metadata.as_str()],
    ))
}
