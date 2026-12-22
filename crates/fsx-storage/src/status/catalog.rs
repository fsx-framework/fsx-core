// SPDX-License-Identifier: GPL-3.0-only
//! Status definitions from the configuration, and startup settlement
//! (`[status.<id>]`).
//!
//! `init`, `migrate --apply` and `serve` call [`sync`] before any work.
//! First it settles every value a stopped core left selected, as derived at
//! this moment with the definition it decayed under: after a crash the
//! values decayed until startup, never after. Then, with the module
//! enabled, it seeds the configured definitions: a new status gets version
//! 1; a changed label, maximum, start or decay advances the version by one;
//! a lowered maximum first clamps the values above it; a status absent from
//! the configuration is retired with its values kept, and one configured
//! again is restored. Every active character gets each configured status
//! it lacks at the start value. With the module disabled, definitions and
//! values stay as they are. Everything is audited; nothing refuses.

use crate::StorageError;
use crate::tx::Transaction;
use fsx_domain::status::{StatusDefinition, StatusSpec, Stored, current};
use rusqlite::{Connection, params};

/// What a sync does, or did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatusPlan {
    /// Statuses new to this world: version 1.
    pub defined: Vec<String>,
    /// Statuses whose definition changes: a new version.
    pub changed: Vec<String>,
    /// Retired statuses configured again with the same definition.
    pub restored: Vec<String>,
    /// Statuses no longer configured: kept, no longer projected.
    pub retired: Vec<String>,
    /// Missing values of active characters, opened at their start value.
    pub values_to_open: u64,
    /// Stored values above a lowered maximum, clamped to it.
    pub clamped: u64,
    /// Values a stopped core left decaying, settled now.
    pub settled: u64,
}

impl StatusPlan {
    pub fn is_empty(&self) -> bool {
        self.defined.is_empty()
            && self.changed.is_empty()
            && self.restored.is_empty()
            && self.retired.is_empty()
            && self.values_to_open == 0
            && self.clamped == 0
            && self.settled == 0
    }
}

fn failed(e: rusqlite::Error) -> StorageError {
    StorageError::failed("status catalog", e)
}

struct Defined {
    id: String,
    label: String,
    max: i64,
    start: i64,
    decay: i64,
    retired: bool,
}

fn stored_definitions(conn: &Connection) -> Result<Vec<Defined>, StorageError> {
    let mut stmt = conn
        .prepare(
            "SELECT status_id, label, max_points, start_points, decay_per_hour, \
             retired_at IS NOT NULL FROM status_definitions ORDER BY status_id",
        )
        .map_err(failed)?;
    stmt.query_map([], |r| {
        Ok(Defined {
            id: r.get(0)?,
            label: r.get(1)?,
            max: r.get(2)?,
            start: r.get(3)?,
            decay: r.get(4)?,
            retired: r.get(5)?,
        })
    })
    .map_err(failed)?
    .collect::<Result<Vec<_>, _>>()
    .map_err(failed)
}

fn differs(s: &Defined, d: &StatusDefinition) -> bool {
    s.label != d.label.as_str()
        || s.max != i64::from(d.spec.max())
        || s.start != i64::from(d.start)
        || s.decay != i64::from(d.spec.decay_per_hour())
}

/// Values above `max_points` of a status.
fn above(conn: &Connection, id: &str, max_points: u32) -> Result<u64, StorageError> {
    let n: i64 = conn
        .query_row(
            "SELECT count(*) FROM character_status WHERE status_id = ?1 AND value_milli > ?2",
            params![id, i64::from(max_points) * 1000],
            |r| r.get(0),
        )
        .map_err(failed)?;
    Ok(u64::try_from(n).unwrap_or(0))
}

/// Active characters without a value for `id`.
fn missing_values(conn: &Connection, id: &str) -> Result<u64, StorageError> {
    let n: i64 = conn
        .query_row(
            "SELECT count(*) FROM characters c WHERE c.status = 'active' AND NOT EXISTS \
             (SELECT 1 FROM character_status v WHERE v.character_id = c.character_id \
              AND v.status_id = ?1)",
            [id],
            |r| r.get(0),
        )
        .map_err(failed)?;
    Ok(u64::try_from(n).unwrap_or(0))
}

/// Compare the configuration with the stored state without writing.
/// `definitions` is `None` when the module is disabled: only the
/// settlement applies then.
pub fn plan(
    conn: &Connection,
    definitions: Option<&[StatusDefinition]>,
) -> Result<StatusPlan, StorageError> {
    let settled: i64 = conn
        .query_row(
            "SELECT count(*) FROM character_status WHERE selected = 1",
            [],
            |r| r.get(0),
        )
        .map_err(failed)?;
    let mut out = StatusPlan {
        settled: u64::try_from(settled).unwrap_or(0),
        ..StatusPlan::default()
    };
    let Some(definitions) = definitions else {
        return Ok(out);
    };
    let stored = stored_definitions(conn)?;
    for d in definitions {
        let id = d.id.as_str();
        match stored.iter().find(|s| s.id == id) {
            None => out.defined.push(id.to_owned()),
            Some(s) if differs(s, d) => {
                out.changed.push(id.to_owned());
                if i64::from(d.spec.max()) < s.max {
                    out.clamped += above(conn, id, d.spec.max())?;
                }
            }
            Some(s) if s.retired => out.restored.push(id.to_owned()),
            Some(_) => {}
        }
        out.values_to_open += missing_values(conn, id)?;
    }
    for s in &stored {
        if !s.retired && !definitions.iter().any(|d| d.id.as_str() == s.id) {
            out.retired.push(s.id.clone());
        }
    }
    Ok(out)
}

/// Apply [`plan`] in one immediate transaction with audit events. The
/// caller holds the world lock; `now_ms` is this startup's moment.
pub fn sync(
    conn: &mut Connection,
    definitions: Option<&[StatusDefinition]>,
    now_ms: i64,
) -> Result<StatusPlan, StorageError> {
    let tx = Transaction::immediate(conn).map_err(failed)?;
    let plan = sync_in(&tx, definitions, now_ms)?;
    tx.commit().map_err(failed)?;
    Ok(plan)
}

/// [`sync`] inside the caller's transaction.
pub fn sync_in(
    tx: &Transaction<'_>,
    definitions: Option<&[StatusDefinition]>,
    now_ms: i64,
) -> Result<StatusPlan, StorageError> {
    let plan = plan(tx, definitions)?;
    let at = now_ms.max(0);
    let now = at.div_euclid(1000);
    let audit = |action: &str, subject: &str| -> Result<(), StorageError> {
        tx.execute(
            "INSERT INTO audit_events (sequence, action, subject, at) VALUES (NULL, ?1, ?2, ?3)",
            params![action, subject, now],
        )
        .map(drop)
        .map_err(failed)
    };
    if plan.settled > 0 {
        let settled = settle_selected(tx, at)?;
        if settled != plan.settled {
            return Err(StorageError::Failed(
                "status catalog: selected values changed during the sync".into(),
            ));
        }
        audit("status.settled", &settled.to_string())?;
    }
    let Some(definitions) = definitions else {
        return Ok(plan);
    };
    for d in definitions {
        let id = d.id.as_str();
        let (label, max, start, decay) = (
            d.label.as_str(),
            d.spec.max(),
            d.start,
            d.spec.decay_per_hour(),
        );
        if plan.defined.iter().any(|x| x == id) {
            tx.execute(
                "INSERT INTO status_definitions (status_id, version, label, max_points, \
                 start_points, decay_per_hour, defined_at) VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6)",
                params![id, label, max, start, decay, now],
            )
            .map_err(failed)?;
            audit("status.defined", &format!("{id}@1"))?;
        } else if plan.changed.iter().any(|x| x == id) {
            // A lowered maximum: clamp the values above it first, so every
            // stored value fits every definition it is stored under.
            let clamped = tx
                .execute(
                    "UPDATE character_status SET value_milli = ?2 \
                     WHERE status_id = ?1 AND value_milli > ?2",
                    params![id, i64::from(max) * 1000],
                )
                .map_err(failed)?;
            if clamped > 0 {
                audit("status.values.clamped", &format!("{id}:{clamped}"))?;
            }
            let version: i64 = tx
                .query_row(
                    "UPDATE status_definitions SET version = version + 1, label = ?2, \
                     max_points = ?3, start_points = ?4, decay_per_hour = ?5, defined_at = ?6, \
                     retired_at = NULL WHERE status_id = ?1 RETURNING version",
                    params![id, label, max, start, decay, now],
                    |r| r.get(0),
                )
                .map_err(failed)?;
            audit("status.changed", &format!("{id}@{version}"))?;
        } else if plan.restored.iter().any(|x| x == id) {
            tx.execute(
                "UPDATE status_definitions SET retired_at = NULL WHERE status_id = ?1",
                [id],
            )
            .map_err(failed)?;
            audit("status.restored", id)?;
        }
    }
    for id in &plan.retired {
        tx.execute(
            "UPDATE status_definitions SET retired_at = ?2 WHERE status_id = ?1",
            params![id, now],
        )
        .map_err(failed)?;
        audit("status.retired", id)?;
    }
    if plan.values_to_open > 0 {
        let opened = tx
            .execute(
                "INSERT INTO character_status \
                 (character_id, status_id, value_milli, as_of_ms, selected) \
                 SELECT c.character_id, d.status_id, d.start_points * 1000, ?1, 0 \
                 FROM characters c JOIN status_definitions d ON d.retired_at IS NULL \
                 WHERE c.status = 'active' AND NOT EXISTS (SELECT 1 FROM character_status v \
                   WHERE v.character_id = c.character_id AND v.status_id = d.status_id)",
                [at],
            )
            .map_err(failed)?;
        if u64::try_from(opened).ok() != Some(plan.values_to_open) {
            return Err(StorageError::Failed(
                "status catalog: the value count changed during the sync".into(),
            ));
        }
        audit("status.values.opened", &opened.to_string())?;
    }
    Ok(plan)
}

/// Store every selected value as derived at `at` and stop its decay.
fn settle_selected(tx: &Transaction<'_>, at: i64) -> Result<u64, StorageError> {
    let rows: Vec<(String, String, i64, i64, i64, i64)> = {
        let mut stmt = tx
            .prepare(
                "SELECT v.character_id, v.status_id, v.value_milli, v.as_of_ms, \
                 d.max_points, d.decay_per_hour FROM character_status v \
                 JOIN status_definitions d ON d.status_id = v.status_id \
                 WHERE v.selected = 1 ORDER BY v.character_id, v.status_id",
            )
            .map_err(failed)?;
        stmt.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .map_err(failed)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(failed)?
    };
    let mut settled = 0u64;
    for (character, status, value, as_of, max, decay) in rows {
        let spec = u32::try_from(max)
            .ok()
            .zip(u32::try_from(decay).ok())
            .and_then(|(m, d)| StatusSpec::new(m, d).ok())
            .ok_or_else(|| {
                StorageError::Failed("status catalog: a stored definition is invalid".into())
            })?;
        let derived = current(
            spec,
            Stored {
                value_milli: value,
                as_of_ms: as_of,
                selected: true,
            },
            at,
        );
        let changed = tx
            .execute(
                "UPDATE character_status SET value_milli = ?1, as_of_ms = ?2, selected = 0 \
                 WHERE character_id = ?3 AND status_id = ?4 AND selected = 1",
                params![derived, at, character, status],
            )
            .map_err(failed)?;
        if changed != 1 {
            return Err(StorageError::Failed(
                "status catalog: a selected value changed during the sync".into(),
            ));
        }
        settled += 1;
    }
    Ok(settled)
}
