// SPDX-License-Identifier: GPL-3.0-only
//! Item definitions and bag defaults from the configuration.
//!
//! `init`, `migrate --apply` and `serve` call [`sync`]: a new item gets
//! version 1; a changed label, or a changed mass or stack limit of an item
//! no container holds, advances the version by one; a changed mass or stack
//! limit of a held item, or an item dropped from the config, is refused and
//! nothing is written. Bag defaults are mirrored, and an active character
//! without a bag (the module was enabled later) gets an empty one. Syncing
//! never issues or refills stock.

use crate::StorageError;
use crate::tx::Transaction;
use fsx_domain::inventory::{Catalog, ItemId};
use rusqlite::{Connection, OptionalExtension, params};

/// What a sync does, or did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogPlan {
    /// Items new to this world: version 1.
    pub defined: Vec<String>,
    /// Items whose label, or whose spec while unheld, changes.
    pub changed: Vec<String>,
    /// Whether the stored bag defaults differ from the config.
    pub bag_defaults: bool,
    /// Active characters without a bag.
    pub bags_to_open: u64,
}

impl CatalogPlan {
    pub fn is_empty(&self) -> bool {
        self.defined.is_empty()
            && self.changed.is_empty()
            && !self.bag_defaults
            && self.bags_to_open == 0
    }
}

fn failed(e: rusqlite::Error) -> StorageError {
    StorageError::failed("inventory catalog", e)
}

struct Stored {
    id: String,
    label: String,
    mass_g: i64,
    stack_limit: i64,
    unique: bool,
}

/// Compare the config with the stored definitions without writing. Refuses
/// a change that needs a migration.
pub fn plan(conn: &Connection, catalog: &Catalog) -> Result<CatalogPlan, StorageError> {
    let mut stmt = conn
        .prepare(
            "SELECT item_id, label, mass_g, stack_limit, unique_instances FROM item_definitions \
             ORDER BY item_id",
        )
        .map_err(failed)?;
    let stored = stmt
        .query_map([], |r| {
            Ok(Stored {
                id: r.get(0)?,
                label: r.get(1)?,
                mass_g: r.get(2)?,
                stack_limit: r.get(3)?,
                unique: r.get(4)?,
            })
        })
        .map_err(failed)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(failed)?;
    for s in &stored {
        if !catalog.items.iter().any(|d| d.id.as_str() == s.id) {
            let name = ItemId::parse(&s.id)
                .map_or_else(|_| "an unrecognized item".into(), |i| format!("items.{i}"));
            return Err(StorageError::refused(format!(
                "{name} is defined in this world; it cannot be removed from the config"
            )));
        }
    }
    let mut out = CatalogPlan::default();
    for d in &catalog.items {
        let Some(s) = stored.iter().find(|s| s.id == d.id.as_str()) else {
            out.defined.push(d.id.to_string());
            continue;
        };
        let spec_changed = s.mass_g != i64::from(d.spec.mass_g())
            || s.stack_limit != i64::from(d.spec.stack_limit())
            || s.unique != d.spec.is_unique();
        if spec_changed && held(conn, &d.id)? {
            return Err(StorageError::refused(format!(
                "items.{}: mass_g, stack_limit or unique differs from the stored definition and the world holds this item; changing it needs a migration",
                d.id
            )));
        }
        if spec_changed || s.label != d.label.as_str() {
            out.changed.push(d.id.to_string());
        }
    }
    let bag: Option<(i64, i64)> = conn
        .query_row(
            "SELECT bag_slot_limit, bag_mass_limit_g FROM inventory_settings WHERE singleton = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(failed)?;
    out.bag_defaults = bag
        != Some((
            i64::from(catalog.bag.slot_limit()),
            i64::from(catalog.bag.mass_limit_g()),
        ));
    let missing: i64 = conn
        .query_row(
            "SELECT count(*) FROM characters c WHERE c.status = 'active' AND NOT EXISTS \
             (SELECT 1 FROM containers b WHERE b.kind = 'bag' AND b.character_id = c.character_id)",
            [],
            |r| r.get(0),
        )
        .map_err(failed)?;
    out.bags_to_open = u64::try_from(missing).unwrap_or(0);
    Ok(out)
}

/// Whether any container holds `item`.
fn held(conn: &Connection, item: &ItemId) -> Result<bool, StorageError> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM item_stacks WHERE item_id = ?1)",
        [item.as_str()],
        |r| r.get(0),
    )
    .map_err(failed)
}

/// Apply [`plan`] in one immediate transaction with audit events. The caller
/// holds the world lock.
pub fn sync(
    conn: &mut Connection,
    catalog: &Catalog,
    now: i64,
) -> Result<CatalogPlan, StorageError> {
    let tx = Transaction::immediate(conn).map_err(failed)?;
    let plan = sync_in(&tx, catalog, now)?;
    tx.commit().map_err(failed)?;
    Ok(plan)
}

/// [`sync`] inside the caller's transaction, which commits the changes
/// with whatever else it holds (an offline grant) or rolls them back.
pub fn sync_in(
    tx: &Transaction<'_>,
    catalog: &Catalog,
    now: i64,
) -> Result<CatalogPlan, StorageError> {
    let plan = plan(tx, catalog)?;
    let audit = |action: &str, subject: &str| -> Result<(), StorageError> {
        tx.execute(
            "INSERT INTO audit_events (sequence, action, subject, at) VALUES (NULL, ?1, ?2, ?3)",
            params![action, subject, now],
        )
        .map(drop)
        .map_err(failed)
    };
    for d in &catalog.items {
        let (id, label) = (d.id.as_str(), d.label.as_str());
        let (mass, limit) = (d.spec.mass_g(), d.spec.stack_limit());
        let unique = d.spec.is_unique();
        if plan.defined.iter().any(|x| x == id) {
            tx.execute(
                "INSERT INTO item_definitions (item_id, version, label, mass_g, stack_limit, defined_at, \
                 unique_instances) VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6)",
                params![id, label, mass, limit, now, unique],
            )
            .map_err(failed)?;
            audit("inventory.item.defined", &format!("{id}@1"))?;
        } else if plan.changed.iter().any(|x| x == id) {
            let version: i64 = tx
                .query_row(
                    "UPDATE item_definitions SET version = version + 1, label = ?2, mass_g = ?3, \
                     stack_limit = ?4, defined_at = ?5, unique_instances = ?6 WHERE item_id = ?1 \
                     RETURNING version",
                    params![id, label, mass, limit, now, unique],
                    |r| r.get(0),
                )
                .map_err(failed)?;
            audit("inventory.item.changed", &format!("{id}@{version}"))?;
        }
    }
    if plan.bag_defaults {
        let (slots, mass) = (catalog.bag.slot_limit(), catalog.bag.mass_limit_g());
        tx.execute(
            "INSERT INTO inventory_settings (singleton, bag_slot_limit, bag_mass_limit_g, updated_at) \
             VALUES (1, ?1, ?2, ?3) ON CONFLICT (singleton) DO UPDATE SET \
             bag_slot_limit = excluded.bag_slot_limit, bag_mass_limit_g = excluded.bag_mass_limit_g, \
             updated_at = excluded.updated_at",
            params![slots, mass, now],
        )
        .map_err(failed)?;
        audit("inventory.bag_defaults.set", &format!("{slots}/{mass}"))?;
    }
    if plan.bags_to_open > 0 {
        tx.execute(
            "INSERT INTO audit_events (sequence, action, subject, at) \
             SELECT NULL, 'inventory.bag.opened', c.character_id, ?1 FROM characters c \
             WHERE c.status = 'active' AND NOT EXISTS \
             (SELECT 1 FROM containers b WHERE b.kind = 'bag' AND b.character_id = c.character_id)",
            [now],
        )
        .map_err(failed)?;
        let opened = tx
            .execute(
                "INSERT INTO containers (kind, character_id, slot_limit, mass_limit_g, opening_version, version, created_at) \
                 SELECT 'bag', c.character_id, s.bag_slot_limit, s.bag_mass_limit_g, 1, 1, ?1 \
                 FROM characters c JOIN inventory_settings s ON s.singleton = 1 \
                 WHERE c.status = 'active' AND NOT EXISTS \
                 (SELECT 1 FROM containers b WHERE b.kind = 'bag' AND b.character_id = c.character_id)",
                [now],
            )
            .map_err(failed)?;
        if u64::try_from(opened).ok() != Some(plan.bags_to_open) {
            return Err(StorageError::Failed(
                "inventory catalog: bag count changed during the sync".into(),
            ));
        }
    }
    Ok(plan)
}
