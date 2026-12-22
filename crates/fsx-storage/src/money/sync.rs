// SPDX-License-Identifier: GPL-3.0-only
//! The account-kind sync: `init`, `migrate
//! --apply` and `serve` call [`sync`] with the economy enabled, before any
//! work; `check` reports [`plan`].
//!
//! The first sync records `[economy] default_account` as the world's
//! default kind in `economy_world` and gives every wallet from before
//! account kinds that kind, in one audited transaction. Balances and
//! postings are untouched, so every ledger history and balance stays
//! exact. Afterwards the default kind never changes.
//!
//! A configuration that would strand or invalidate stored money is
//! refused, never repaired: a different default kind, a wallet holding
//! money in a kind no longer configured, a wallet below its kind's floor,
//! or a group account holding money whose group no longer has
//! `account = true`.

use super::failed;
use crate::StorageError;
use crate::economy::Settings;
use crate::tx::Transaction;
use rusqlite::{Connection, OptionalExtension, params};

/// What a sync does, or did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KindPlan {
    /// The world's default kind before this sync, if it had one.
    pub recorded: Option<String>,
    /// Wallets from before account kinds, given the default kind now.
    pub assigned: u64,
}

impl KindPlan {
    pub fn is_empty(&self) -> bool {
        self.recorded.is_some() && self.assigned == 0
    }
}

/// What [`sync`] would do, or why it refuses. Writes nothing.
pub fn plan(conn: &Connection, settings: &Settings) -> Result<KindPlan, StorageError> {
    let f = failed("account kinds");
    let recorded: Option<String> = conn
        .query_row(
            "SELECT default_kind FROM economy_world WHERE singleton = 1",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(&f)?;
    let default = settings.default_kind();
    if let Some(r) = &recorded
        && r != default.as_str()
    {
        return Err(StorageError::refused(format!(
            "economy.default_account is {default} but this world's default account kind is {r}; \
             the default kind of a world never changes"
        )));
    }
    let assigned: i64 = conn
        .query_row(
            "SELECT count(*) FROM wallets WHERE owner_kind IN ('character', 'group') \
             AND kind IS NULL",
            [],
            |r| r.get(0),
        )
        .map_err(&f)?;
    let assigned = u64::try_from(assigned).unwrap_or(0);
    // Each stored kind with money, and its lowest balance.
    let mut stmt = conn
        .prepare(
            "SELECT kind, min(balance), max(balance <> 0) FROM wallets \
             WHERE owner_kind IN ('character', 'group') AND kind IS NOT NULL GROUP BY kind",
        )
        .map_err(&f)?;
    let kinds: Vec<(String, i64, bool)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .and_then(|rows| rows.collect())
        .map_err(&f)?;
    for (kind, lowest, held) in kinds {
        let def = fsx_domain::money::AccountKind::parse(&kind)
            .ok()
            .and_then(|k| settings.money.kinds.get(&k).cloned());
        match def {
            None if held => {
                return Err(StorageError::refused(format!(
                    "wallets hold money in account kind {kind}, which is not configured; \
                     configure [economy.accounts.{kind}] again"
                )));
            }
            Some(d) if lowest < d.floor => {
                return Err(StorageError::refused(format!(
                    "a wallet of account kind {kind} is below the configured floor {}; \
                     lower the floor or settle the balance first",
                    d.floor
                )));
            }
            _ => {}
        }
    }
    let mut stmt = conn
        .prepare(
            "SELECT DISTINCT group_id FROM wallets WHERE owner_kind = 'group' AND balance <> 0 \
             ORDER BY group_id",
        )
        .map_err(&f)?;
    let groups: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .and_then(|rows| rows.collect())
        .map_err(&f)?;
    for g in groups {
        let configured = fsx_domain::groups::GroupId::parse(&g)
            .ok()
            .is_some_and(|id| settings.money.account(&id).is_some());
        if !configured {
            return Err(StorageError::refused(format!(
                "the account of group {g} holds money but the group has no account = true; \
                 configure it again"
            )));
        }
    }
    Ok(KindPlan { recorded, assigned })
}

/// [`plan`], then apply it in one transaction.
pub fn sync(
    conn: &mut Connection,
    settings: &Settings,
    now: i64,
) -> Result<KindPlan, StorageError> {
    let tx = Transaction::immediate(conn).map_err(failed("account kinds"))?;
    let plan = sync_in(&tx, settings, now)?;
    tx.commit().map_err(failed("account kinds"))?;
    Ok(plan)
}

/// [`sync`] inside the caller's transaction.
pub fn sync_in(
    tx: &Transaction<'_>,
    settings: &Settings,
    now: i64,
) -> Result<KindPlan, StorageError> {
    let plan = plan(tx, settings)?;
    if plan.is_empty() {
        return Ok(plan);
    }
    let f = failed("account kinds");
    let default = settings.default_kind();
    if plan.recorded.is_none() {
        tx.execute(
            "INSERT INTO economy_world (singleton, default_kind, assigned_at) VALUES (1, ?1, ?2)",
            params![default.as_str(), now],
        )
        .map_err(&f)?;
    }
    let assigned = tx
        .execute(
            "UPDATE wallets SET kind = ?1 WHERE owner_kind IN ('character', 'group') \
             AND kind IS NULL",
            [default.as_str()],
        )
        .map_err(&f)?;
    if u64::try_from(assigned).ok() != Some(plan.assigned) {
        return Err(StorageError::Failed(
            "account kinds: the assigned wallets changed during the sync".into(),
        ));
    }
    let subject = serde_json::json!({
        "defaultKind": default.as_str(),
        "wallets": plan.assigned,
    })
    .to_string();
    tx.execute(
        "INSERT INTO audit_events (sequence, action, subject, at) \
         VALUES (NULL, 'money.kinds.assigned', ?1, ?2)",
        params![subject, now],
    )
    .map_err(&f)?;
    Ok(plan)
}

/// Whether the world still has wallets from before account kinds.
pub fn unassigned(conn: &Connection) -> Result<bool, StorageError> {
    conn.query_row(
        "SELECT count(*) FROM wallets WHERE owner_kind IN ('character', 'group') \
         AND kind IS NULL",
        [],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .map_err(failed("account kinds"))
}
