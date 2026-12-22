// SPDX-License-Identifier: GPL-3.0-only
//! The world data store: one namespace per resource, not tied to a character.
//! The same rules as the character data store except the key limit, 4,096 per
//! namespace. Writes are resource-level: the receipt belongs to the
//! resource's reserved actor, and the namespace is always the caller's own.
//! The schema is migration `WORLD_GROUPS_MIGRATION`.

use crate::cached::Cached;
use crate::identity::{
    Entry, SqliteStorage, commit, expect_one, find, integrity, outside_era, receipt, record,
};
use fsx_core::identity::{DataEntry, DataEvent, SharedKey};
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::{Actor, Scope};
use fsx_domain::data::{DataKey, DataVersion, KeyPrefix, Namespace, SET_VERSION, SetShared, Write};
use fsx_types::{EraId, ErrorCode};
use rusqlite::{Connection, OptionalExtension, params};

fn bad(what: &str) -> Fault {
    Fault::Integrity(format!("stored world data {what} is invalid"))
}

fn version(n: i64) -> Result<DataVersion, Fault> {
    u64::try_from(n)
        .ok()
        .and_then(|n| DataVersion::new(n).ok())
        .ok_or_else(|| bad("version"))
}

/// Up to `limit` of `keys` in a namespace above `after`, in key order.
pub(crate) fn entries(
    conn: &Connection,
    namespace: &Namespace,
    keys: &[DataKey],
    after: Option<&DataKey>,
    limit: usize,
) -> Result<Vec<DataEntry>, Fault> {
    let mut wanted: Vec<&DataKey> = keys
        .iter()
        .filter(|k| after.is_none_or(|a| *k > a))
        .collect();
    wanted.sort();
    wanted.dedup();
    let mut stmt = conn
        .prepare_cached("SELECT value, version FROM world_data WHERE namespace = ?1 AND key = ?2")
        .map_err(integrity)?;
    let mut out = Vec::with_capacity(limit.min(wanted.len()));
    for key in wanted {
        if out.len() >= limit {
            break;
        }
        let row: Option<(String, i64)> = stmt
            .query_row(params![namespace.as_str(), key.as_str()], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()
            .map_err(integrity)?;
        if let Some((value, v)) = row {
            out.push(DataEntry {
                key: key.clone(),
                value,
                version: version(v)?,
            });
        }
    }
    Ok(out)
}

/// Up to `limit` keys starting with `prefix` above `after`, in key order,
/// with versions and value sizes.
pub(crate) fn keys(
    conn: &Connection,
    namespace: &Namespace,
    prefix: &KeyPrefix,
    after: Option<&DataKey>,
    limit: usize,
) -> Result<Vec<SharedKey>, Fault> {
    let limit = i64::try_from(limit).map_err(|_| bad("page size"))?;
    // Keys hold no GLOB metacharacters, so the prefix is literal.
    let pattern = format!("{}*", prefix.as_str());
    let mut stmt = conn
        .prepare_cached(
            "SELECT key, version, length(CAST(value AS BLOB)) FROM world_data \
             WHERE namespace = ?1 AND key GLOB ?2 AND key > ?3 ORDER BY key LIMIT ?4",
        )
        .map_err(integrity)?;
    let rows = stmt
        .query_map(
            params![
                namespace.as_str(),
                pattern,
                after.map_or("", DataKey::as_str),
                limit
            ],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )
        .map_err(integrity)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(integrity)?;
    rows.into_iter()
        .map(|(key, v, size)| {
            Ok(SharedKey {
                key: DataKey::parse(&key).map_err(|_| bad("key"))?,
                version: version(v)?,
                size: usize::try_from(size).map_err(|_| bad("size"))?,
            })
        })
        .collect()
}

/// `data.setShared`: one transaction, and the `world.data` event of a
/// committed write that changed a key.
pub(crate) fn set(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &SetShared,
    now_ms: i64,
) -> Result<(Answer, Option<DataEvent>), Fault> {
    let intent = input.intent();
    let low = s.low_space();
    let tx = match s.begin()? {
        Ok(tx) => tx,
        Err(r) => return Ok((Err(r), None)),
    };
    if let Some(row) = find(&tx, scope)? {
        if row.status == "cancelled" || row.intent.as_deref() == Some(&intent) {
            return Ok((Ok(receipt(&scope.operation, &row)?), None));
        }
        return Ok((
            Err(Refusal::new(
                ErrorCode::IdConflict,
                "operation ID reused with different input",
            )),
            None,
        ));
    }
    if scope.operation.era() != *era {
        return Ok((Err(outside_era()), None));
    }
    if let Some(r) = low {
        return Ok((Err(r), None));
    }
    if !matches!(scope.actor, Actor::Resource(_)) || scope.resource != input.namespace {
        return Err(bad("namespace scope"));
    }
    let ns = input.namespace.as_str();
    let key = input.key.as_str();
    let current: Option<i64> = tx
        .query_row_cached(
            "SELECT version FROM world_data WHERE namespace = ?1 AND key = ?2",
            params![ns, key],
            |r| r.get(0),
        )
        .optional()
        .map_err(integrity)?;
    let count: i64 = tx
        .query_row_cached(
            "SELECT count(*) FROM world_data WHERE namespace = ?1",
            [ns],
            |r| r.get(0),
        )
        .map_err(integrity)?;
    let last: Option<i64> = tx
        .query_row_cached(
            "SELECT last_version FROM world_data_namespaces WHERE namespace = ?1",
            [ns],
            |r| r.get(0),
        )
        .optional()
        .map_err(integrity)?;
    let planned = input.plan(
        current.map(version).transpose()?,
        usize::try_from(count).map_err(|_| bad("key count"))?,
        version(last.unwrap_or(0))?,
    );
    let mut written = DataVersion::ABSENT;
    let mut changed = false;
    let (status, reason) = match planned {
        Err(reason) => (Status::Declined, Some(reason)),
        Ok(write) => {
            match write {
                Write::Put(next) => {
                    let next_n = i64::try_from(next.get()).map_err(|_| bad("version"))?;
                    if last.is_none() {
                        expect_one(tx.execute_cached(
                            "INSERT INTO world_data_namespaces (namespace, last_version) VALUES (?1, 0)",
                            [ns],
                        ))?;
                    }
                    expect_one(tx.execute_cached(
                        "UPDATE world_data_namespaces SET last_version = ?1 \
                         WHERE namespace = ?2 AND last_version = ?3",
                        params![next_n, ns, last.unwrap_or(0)],
                    ))?;
                    let value = input.value.as_ref().ok_or_else(|| bad("planned value"))?;
                    // An update in place: the key limit's trigger is on
                    // inserts, and an update adds no key.
                    let sql = if current.is_some() {
                        "UPDATE world_data SET value = ?3, version = ?4, updated_at_ms = ?5 \
                         WHERE namespace = ?1 AND key = ?2"
                    } else {
                        "INSERT INTO world_data (namespace, key, value, version, updated_at_ms) \
                         VALUES (?1, ?2, ?3, ?4, ?5)"
                    };
                    expect_one(
                        tx.execute_cached(sql, params![ns, key, value.as_str(), next_n, now_ms]),
                    )?;
                    written = next;
                    changed = true;
                }
                Write::Delete => {
                    expect_one(tx.execute_cached(
                        "DELETE FROM world_data WHERE namespace = ?1 AND key = ?2 AND version = ?3",
                        params![ns, key, current],
                    ))?;
                    changed = true;
                }
                Write::Nothing => {}
            }
            (Status::Committed, None)
        }
    };
    let result = serde_json::json!({"version": written.to_string()}).to_string();
    let row = record(
        &tx,
        scope,
        era,
        &Entry {
            command: "data.setShared",
            version: SET_VERSION,
            intent: Some(&intent),
            status,
            reason,
            result: (status == Status::Committed).then_some(result.as_str()),
            subject: Some(ns),
        },
        now_ms / 1000,
    )?;
    if changed {
        let v = i64::try_from(written.get()).map_err(|_| bad("version"))?;
        expect_one(tx.execute_cached(
            "INSERT INTO world_data_changes (key_id, namespace, key, version, at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![row.key_id, ns, key, v, now_ms],
        ))?;
    }
    commit(tx)?;
    let event = changed.then(|| DataEvent {
        character: None,
        namespace: input.namespace.clone(),
        key: input.key.clone(),
        version: written,
    });
    Ok((Ok(receipt(&scope.operation, &row)?), event))
}

/// Independent checks for `fsx-server reconcile`: every change has its
/// committed receipt, each key is at its latest change's version, each
/// namespace's counter at its highest write, and the limits hold.
pub(crate) const CHECKS: &[(&str, &str)] = &[
    (
        "worldDataChangesHaveCommittedReceipts",
        "SELECT CAST(c.change_id AS TEXT) FROM world_data_changes c \
         LEFT JOIN operation_receipts r ON r.key_id = c.key_id \
         WHERE r.status IS NOT 'committed' OR r.command IS NOT 'data.setShared'",
    ),
    (
        "worldDataKeysMatchLatestChange",
        "SELECT d.namespace || ':' || d.key FROM world_data d \
         WHERE d.version IS NOT (SELECT c.version FROM world_data_changes c \
           WHERE c.namespace = d.namespace AND c.key = d.key \
           ORDER BY c.change_id DESC LIMIT 1)",
    ),
    (
        "worldDataNamespacesMatchChanges",
        "SELECT n.namespace FROM world_data_namespaces n \
         WHERE n.last_version <> coalesce((SELECT max(c.version) FROM world_data_changes c \
           WHERE c.namespace = n.namespace AND c.version > 0), 0)",
    ),
    (
        "worldDataWithinLimits",
        "SELECT namespace FROM world_data GROUP BY namespace HAVING count(*) > 4096 \
         UNION ALL SELECT namespace || ':' || key FROM world_data \
         WHERE length(CAST(value AS BLOB)) > 8192",
    ),
];

/// Totals under `totals.identity` in the reconcile report.
pub(crate) const TOTALS: &[(&str, &str)] = &[
    ("worldDataKeys", "SELECT count(*) FROM world_data"),
    (
        "worldDataChanges",
        "SELECT count(*) FROM world_data_changes",
    ),
];
