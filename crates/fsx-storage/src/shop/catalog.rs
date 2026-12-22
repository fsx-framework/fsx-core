// SPDX-License-Identifier: GPL-3.0-only
//! Merchants and offers from the configuration.
//!
//! `init`, `migrate --apply` and `serve` call [`sync`] after the item
//! catalog: a new merchant gets its row, an empty stock container with the
//! configured limits and a zero wallet in the configured currency; a new
//! offer version is stored and activated; an offer dropped from the config
//! is retired (its versions and sales are kept). A merchant dropped from the
//! config, changed merchant limits, or changed terms under a stored offer
//! version are refused and nothing is written. Syncing never issues
//! currency or refills stock.

use crate::StorageError;
use crate::tx::Transaction;
use fsx_domain::economy::Currency;
use fsx_domain::shop::{ShopCatalog, Terms};
use rusqlite::{Connection, OptionalExtension, params};

/// What a sync does, or did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShopPlan {
    /// Merchants new to this world: row, stock container and wallet.
    pub merchants: Vec<String>,
    /// Known merchants without a wallet in the configured currency.
    pub wallets: Vec<String>,
    /// Offer versions new to this world, as `id@version`.
    pub defined: Vec<String>,
    /// Offers whose active version changes, as `id@version`.
    pub activated: Vec<String>,
    /// Active offers no longer configured.
    pub retired: Vec<String>,
}

impl ShopPlan {
    pub fn is_empty(&self) -> bool {
        self.merchants.is_empty()
            && self.wallets.is_empty()
            && self.defined.is_empty()
            && self.activated.is_empty()
            && self.retired.is_empty()
    }
}

fn failed(e: rusqlite::Error) -> StorageError {
    StorageError::failed("shop catalog", e)
}

fn fault(f: fsx_core::outcome::Fault) -> StorageError {
    StorageError::Failed(f.to_string())
}

fn strings(conn: &Connection, sql: &str) -> Result<Vec<String>, StorageError> {
    let mut stmt = conn.prepare(sql).map_err(failed)?;
    let rows = stmt
        .query_map([], |r| r.get(0))
        .map_err(failed)?
        .collect::<Result<Vec<String>, _>>()
        .map_err(failed)?;
    Ok(rows)
}

fn shown(id: &str) -> String {
    fsx_domain::shop::MerchantId::parse(id)
        .map_or_else(|_| "an unrecognized key".into(), |m| m.to_string())
}

/// Compare the config with the stored merchants and offers without writing.
/// Refuses a change that needs a migration or a new offer version.
pub fn plan(
    conn: &Connection,
    catalog: &ShopCatalog,
    currency: Currency,
) -> Result<ShopPlan, StorageError> {
    let mut out = ShopPlan::default();
    for stored in strings(
        conn,
        "SELECT merchant_id FROM merchants ORDER BY merchant_id",
    )? {
        if !catalog.merchants.iter().any(|m| m.id.as_str() == stored) {
            return Err(StorageError::refused(format!(
                "merchants.{} is defined in this world; it cannot be removed from the config",
                shown(&stored)
            )));
        }
    }
    for m in &catalog.merchants {
        let id = m.id.as_str();
        let known: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM merchants WHERE merchant_id = ?1)",
                [id],
                |r| r.get(0),
            )
            .map_err(failed)?;
        if !known {
            out.merchants.push(id.to_owned());
            continue;
        }
        let limits: Option<(u32, u32)> = conn
            .query_row(
                "SELECT slot_limit, mass_limit_g FROM containers WHERE kind = 'stock' AND merchant_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(failed)?;
        if limits != Some((m.limits.slot_limit(), m.limits.mass_limit_g())) {
            return Err(StorageError::refused(format!(
                "merchants.{id}: slot_limit or mass_limit_g differs from the stored stock container; changing it needs a migration"
            )));
        }
        if crate::economy::merchant_wallet(conn, &m.id, currency)
            .map_err(fault)?
            .is_none()
        {
            out.wallets.push(id.to_owned());
        }
    }
    for t in &catalog.offers {
        plan_offer(conn, t, &mut out)?;
    }
    for active in strings(conn, "SELECT offer_id FROM active_offers ORDER BY offer_id")? {
        if !catalog.offers.iter().any(|t| t.id.as_str() == active) {
            out.retired.push(active);
        }
    }
    Ok(out)
}

fn plan_offer(conn: &Connection, t: &Terms, out: &mut ShopPlan) -> Result<(), StorageError> {
    // The item exists: the configuration names a configured item and the
    // item catalog syncs first; the offers' foreign key enforces it anyway.
    let id = t.id.as_str();
    let versions = super::offer_versions(conn, id).map_err(fault)?;
    match versions.iter().find(|v| v.version == t.version) {
        Some(stored) if stored != t => {
            return Err(StorageError::refused(format!(
                "offers.\"{id}\": version {} is stored with different terms; publish new terms under a new version",
                t.version
            )));
        }
        Some(_) => {}
        None => out.defined.push(format!("{id}@{}", t.version)),
    }
    let active: Option<i64> = conn
        .query_row(
            "SELECT version FROM active_offers WHERE offer_id = ?1",
            [id],
            |r| r.get(0),
        )
        .optional()
        .map_err(failed)?;
    if active != Some(i64::from(t.version.get())) {
        out.activated.push(format!("{id}@{}", t.version));
    }
    Ok(())
}

/// Apply [`plan`] in one immediate transaction with audit events. The caller
/// holds the world lock and has synced the item catalog.
pub fn sync(
    conn: &mut Connection,
    catalog: &ShopCatalog,
    currency: Currency,
    now: i64,
) -> Result<ShopPlan, StorageError> {
    let tx = Transaction::immediate(conn).map_err(failed)?;
    let plan = sync_in(&tx, catalog, currency, now)?;
    tx.commit().map_err(failed)?;
    Ok(plan)
}

/// [`sync`] inside the caller's transaction, after the item catalog's
/// sync; the caller commits the changes with whatever else it holds (an
/// offline grant) or rolls them back.
pub fn sync_in(
    tx: &Transaction<'_>,
    catalog: &ShopCatalog,
    currency: Currency,
    now: i64,
) -> Result<ShopPlan, StorageError> {
    let plan = plan(tx, catalog, currency)?;
    let audit = |action: &str, subject: &str| -> Result<(), StorageError> {
        tx.execute(
            "INSERT INTO audit_events (sequence, action, subject, at) VALUES (NULL, ?1, ?2, ?3)",
            params![action, subject, now],
        )
        .map(drop)
        .map_err(failed)
    };
    for m in &catalog.merchants {
        let id = m.id.as_str();
        if plan.merchants.iter().any(|x| x == id) {
            tx.execute(
                "INSERT INTO merchants (merchant_id, created_at) VALUES (?1, ?2)",
                params![id, now],
            )
            .map_err(failed)?;
            tx.execute(
                "INSERT INTO containers (kind, merchant_id, slot_limit, mass_limit_g, opening_version, version, created_at) \
                 VALUES ('stock', ?1, ?2, ?3, 1, 1, ?4)",
                params![id, m.limits.slot_limit(), m.limits.mass_limit_g(), now],
            )
            .map_err(failed)?;
            audit("shop.merchant.opened", id)?;
        }
        if plan.merchants.iter().chain(&plan.wallets).any(|x| x == id) {
            crate::economy::open_merchant_wallet(tx, &m.id, currency, now).map_err(fault)?;
            audit("shop.wallet.opened", &format!("{id}:{currency}"))?;
        }
    }
    for t in &catalog.offers {
        let key = format!("{}@{}", t.id, t.version);
        if plan.defined.contains(&key) {
            let (group, grade, duty) = match &t.requirement {
                Some(r) => (
                    Some(r.group.as_str()),
                    Some(r.min_grade.get()),
                    i64::from(r.on_duty),
                ),
                None => (None, None, 0),
            };
            tx.execute(
                "INSERT INTO offers (offer_id, version, merchant_id, item_id, unit_price, currency, \
                 max_quantity, access, group_id, min_grade, on_duty, defined_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    t.id.as_str(),
                    t.version.get(),
                    t.merchant.as_str(),
                    t.item.as_str(),
                    i64::try_from(t.unit_price.get()).unwrap_or(i64::MAX),
                    t.currency.as_str(),
                    t.max_quantity.get(),
                    t.access.as_str(),
                    group,
                    grade,
                    duty,
                    now
                ],
            )
            .map_err(failed)?;
            audit("shop.offer.defined", &key)?;
        }
        if plan.activated.contains(&key) {
            tx.execute(
                "INSERT INTO active_offers (offer_id, version, activated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT (offer_id) DO UPDATE SET version = excluded.version, \
                 activated_at = excluded.activated_at",
                params![t.id.as_str(), t.version.get(), now],
            )
            .map_err(failed)?;
            audit("shop.offer.activated", &key)?;
        }
    }
    for id in &plan.retired {
        tx.execute("DELETE FROM active_offers WHERE offer_id = ?1", [id])
            .map_err(failed)?;
        audit("shop.offer.retired", id)?;
    }
    Ok(plan)
}
