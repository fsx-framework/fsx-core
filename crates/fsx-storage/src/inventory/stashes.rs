// SPDX-License-Identifier: GPL-3.0-only
//! Stash definitions from `[stashes.<id>]`: seeded with the item catalog at
//! `init`, `migrate --apply` and `serve`.
//!
//! [`plan`] compares the configuration with the world without writing;
//! [`sync`] applies it in one immediate transaction with audit events. A
//! new stash is defined; a changed label, policy, owner or limit updates
//! the definition; a shared stash gets its one container; the containers
//! of a stash take changed limits. A stash removed from the configuration
//! keeps its row, marked removed. Refused, with nothing written and the
//! stash named: removing a stash that holds items, changing its owner while
//! it holds items, and limits that a container of it no longer fits. The
//! schema enforces the same rules (migration 9).

use crate::StorageError;
use crate::cached::Cached;
use crate::tx::Transaction;
use fsx_domain::containers::{StashDef, StashOwner};
use rusqlite::{Connection, OptionalExtension, params};

/// What a stash sync does, or did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StashPlan {
    /// Stashes new to this world.
    pub defined: Vec<String>,
    /// Stored stashes whose label, policy, owner or limits change.
    pub changed: Vec<String>,
    /// Shared stashes whose one container is created.
    pub opened: Vec<String>,
    /// Stashes whose existing containers take new limits.
    pub limits: Vec<String>,
    /// Stored stashes the configuration no longer has (all empty).
    pub removed: Vec<String>,
}

impl StashPlan {
    pub fn is_empty(&self) -> bool {
        self.defined.is_empty()
            && self.changed.is_empty()
            && self.opened.is_empty()
            && self.limits.is_empty()
            && self.removed.is_empty()
    }
}

fn failed(e: rusqlite::Error) -> StorageError {
    StorageError::failed("stash definitions", e)
}

/// One stored definition's columns.
#[derive(Debug, PartialEq, Eq)]
struct Stored {
    label: String,
    owner: String,
    slots: i64,
    mass: i64,
    group: Option<String>,
    min_grade: Option<i64>,
    on_duty: i64,
    removed: bool,
}

impl Stored {
    fn of(d: &StashDef) -> Stored {
        let r = d.requirement.as_ref();
        Stored {
            label: d.label.as_str().to_owned(),
            owner: d.owner.as_str().to_owned(),
            slots: i64::from(d.limits.slot_limit()),
            mass: i64::from(d.limits.mass_limit_g()),
            group: r.map(|r| r.group.as_str().to_owned()),
            min_grade: r.map(|r| i64::from(r.min_grade.get())),
            on_duty: i64::from(r.is_some_and(|r| r.on_duty)),
            removed: false,
        }
    }
}

fn stored(conn: &Connection) -> Result<Vec<(String, Stored)>, StorageError> {
    let mut stmt = conn
        .prepare(
            "SELECT stash_id, label, owner, slot_limit, mass_limit_g, group_id, min_grade, \
             on_duty, removed_at IS NOT NULL FROM stashes WHERE resource IS NULL \
             ORDER BY stash_id",
        )
        .map_err(failed)?;
    stmt.query_map([], |r| {
        Ok((
            r.get(0)?,
            Stored {
                label: r.get(1)?,
                owner: r.get(2)?,
                slots: r.get(3)?,
                mass: r.get(4)?,
                group: r.get(5)?,
                min_grade: r.get(6)?,
                on_duty: r.get(7)?,
                removed: r.get(8)?,
            },
        ))
    })
    .map_err(failed)?
    .collect::<Result<Vec<_>, _>>()
    .map_err(failed)
}

/// Whether any container of `stash` holds items.
fn holds(conn: &Connection, stash: &str) -> Result<bool, StorageError> {
    conn.query_row_cached(
        concat!(
            "SELECT EXISTS (SELECT 1 FROM item_stacks s WHERE s.container_id IN (",
            super::stash_containers!(),
            "))"
        ),
        [stash],
        |r| r.get(0),
    )
    .map_err(failed)
}

/// Whether every container of `stash` fits `slots` and `mass`, and whether
/// any of them has other limits now.
fn limits(
    conn: &Connection,
    stash: &str,
    slots: i64,
    mass: i64,
) -> Result<(bool, bool), StorageError> {
    conn.query_row_cached(
        concat!(
            "SELECT \
             NOT EXISTS (SELECT 1 FROM containers c WHERE c.container_id IN (",
            super::stash_containers!(),
            ") AND ( \
               EXISTS (SELECT 1 FROM item_stacks s WHERE s.container_id = c.container_id AND s.slot > ?2) \
               OR (SELECT coalesce(sum(s.quantity * d.mass_g), 0) FROM item_stacks s \
                   JOIN item_definitions d ON d.item_id = s.item_id \
                   WHERE s.container_id = c.container_id) > ?3)), \
             EXISTS (SELECT 1 FROM containers c WHERE c.container_id IN (",
            super::stash_containers!(),
            ") AND (c.slot_limit <> ?2 OR c.mass_limit_g <> ?3))"
        ),
        params![stash, slots, mass],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .map_err(failed)
}

/// Compare the configured stashes with the world without writing.
pub fn plan(conn: &Connection, defs: &[StashDef]) -> Result<StashPlan, StorageError> {
    let stored = stored(conn)?;
    let mut out = StashPlan::default();
    for (id, s) in &stored {
        if s.removed || defs.iter().any(|d| d.id.as_str() == id) {
            continue;
        }
        if holds(conn, id)? {
            return Err(StorageError::refused(format!(
                "stashes.{id} holds items in this world; it cannot be removed from the config"
            )));
        }
        out.removed.push(id.clone());
    }
    for d in defs {
        let id = d.id.as_str();
        let want = Stored::of(d);
        // A runtime stash's ID is its resource's.
        let runtime: Option<String> = conn
            .query_row_cached(
                "SELECT resource FROM stashes WHERE stash_id = ?1 AND resource IS NOT NULL",
                [id],
                |r| r.get(0),
            )
            .optional()
            .map_err(failed)?;
        if let Some(r) = runtime {
            return Err(StorageError::refused(format!(
                "stashes.{id}: the resource {r:.64} defined a runtime stash with this ID; choose another ID"
            )));
        }
        match stored.iter().find(|(s, _)| s == id) {
            None => out.defined.push(id.to_owned()),
            Some((_, have)) => {
                if have.owner != want.owner && holds(conn, id)? {
                    return Err(StorageError::refused(format!(
                        "stashes.{id}: owner differs from the stored stash and it holds items; empty it first"
                    )));
                }
                let (fits, differ) = limits(conn, id, want.slots, want.mass)?;
                if !fits {
                    return Err(StorageError::refused(format!(
                        "stashes.{id}: slot_limit or mass_limit_g is below what a container of this stash holds; empty it or keep the limits"
                    )));
                }
                if differ {
                    out.limits.push(id.to_owned());
                }
                if *have != want {
                    out.changed.push(id.to_owned());
                }
            }
        }
        if d.owner == StashOwner::Shared {
            let exists: Option<i64> = conn
                .query_row_cached(
                    "SELECT container_id FROM containers \
                     WHERE kind = 'stash' AND stash_id = ?1 AND character_id IS NULL",
                    [id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(failed)?;
            if exists.is_none() {
                out.opened.push(id.to_owned());
            }
        }
    }
    Ok(out)
}

/// Apply [`plan`] in one immediate transaction. The caller holds the world
/// lock.
pub fn sync(conn: &mut Connection, defs: &[StashDef], now: i64) -> Result<StashPlan, StorageError> {
    let tx = Transaction::immediate(conn).map_err(failed)?;
    let plan = sync_in(&tx, defs, now)?;
    tx.commit().map_err(failed)?;
    Ok(plan)
}

/// [`sync`] inside the caller's transaction.
pub fn sync_in(
    tx: &Transaction<'_>,
    defs: &[StashDef],
    now: i64,
) -> Result<StashPlan, StorageError> {
    let plan = plan(tx, defs)?;
    let audit = |action: &str, subject: &str| -> Result<(), StorageError> {
        tx.execute_cached(
            "INSERT INTO audit_events (sequence, action, subject, at) VALUES (NULL, ?1, ?2, ?3)",
            params![action, subject, now],
        )
        .map(drop)
        .map_err(failed)
    };
    for id in &plan.removed {
        tx.execute_cached(
            "UPDATE stashes SET removed_at = ?1 WHERE stash_id = ?2",
            params![now, id],
        )
        .map_err(failed)?;
        audit("inventory.stash.removed", id)?;
    }
    for d in defs {
        let id = d.id.as_str();
        let w = Stored::of(d);
        if plan.defined.iter().any(|x| x == id) {
            tx.execute_cached(
                "INSERT INTO stashes (stash_id, label, owner, slot_limit, mass_limit_g, group_id, \
                 min_grade, on_duty, defined_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    id,
                    w.label,
                    w.owner,
                    w.slots,
                    w.mass,
                    w.group,
                    w.min_grade,
                    w.on_duty,
                    now
                ],
            )
            .map_err(failed)?;
            audit("inventory.stash.defined", id)?;
        } else if plan.changed.iter().any(|x| x == id) {
            tx.execute_cached(
                "UPDATE stashes SET label = ?2, owner = ?3, slot_limit = ?4, mass_limit_g = ?5, \
                 group_id = ?6, min_grade = ?7, on_duty = ?8, defined_at = ?9, removed_at = NULL \
                 WHERE stash_id = ?1",
                params![
                    id,
                    w.label,
                    w.owner,
                    w.slots,
                    w.mass,
                    w.group,
                    w.min_grade,
                    w.on_duty,
                    now
                ],
            )
            .map_err(failed)?;
            audit("inventory.stash.changed", id)?;
        }
        if plan.limits.iter().any(|x| x == id) {
            tx.execute_cached(
                concat!(
                    "UPDATE containers SET slot_limit = ?2, mass_limit_g = ?3 \
                     WHERE container_id IN (",
                    super::stash_containers!(),
                    ") AND (slot_limit <> ?2 OR mass_limit_g <> ?3)"
                ),
                params![id, w.slots, w.mass],
            )
            .map_err(failed)?;
            audit(
                "inventory.stash.limits",
                &format!("{id}:{}/{}", w.slots, w.mass),
            )?;
        }
        if plan.opened.iter().any(|x| x == id) {
            tx.execute_cached(
                "INSERT INTO containers (kind, stash_id, slot_limit, mass_limit_g, \
                 opening_version, version, created_at) VALUES ('stash', ?1, ?2, ?3, 1, 1, ?4)",
                params![id, w.slots, w.mass, now],
            )
            .map_err(failed)?;
            audit("inventory.stash.opened", id)?;
        }
    }
    Ok(plan)
}
