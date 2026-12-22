// SPDX-License-Identifier: GPL-3.0-only
//! Account data: one namespace per resource and account, with the character
//! data store's limits (64 keys, 8 KiB values). A key's version comes from
//! one counter per namespace and account, and every committed write is
//! journalled for the reconcile.

use super::open;
use crate::cached::Cached;
use crate::identity::{Entry, SqliteStorage, expect_one, integrity, receipt, record};
use fsx_core::identity::DataEntry;
use fsx_core::outcome::{Answer, Fault, Status};
use fsx_core::storage::Scope;
use fsx_domain::data::{DataKey, DataVersion, Namespace, SET_VERSION, SetAccountData, Write};
use fsx_types::{AccountId, EraId};
use rusqlite::{Connection, OptionalExtension, params};

fn version(n: i64) -> Result<DataVersion, Fault> {
    u64::try_from(n)
        .ok()
        .and_then(|n| DataVersion::new(n).ok())
        .ok_or_else(|| Fault::Integrity("stored account data version is invalid".into()))
}

/// Up to `limit` keys of an account's namespace above `after`, in key
/// order, only `keys` when given.
pub(super) fn entries(
    conn: &Connection,
    account: &AccountId,
    namespace: &Namespace,
    keys: Option<&[DataKey]>,
    after: Option<&DataKey>,
    limit: usize,
) -> Result<Vec<DataEntry>, Fault> {
    let lim = i64::try_from(limit).map_err(|_| Fault::Integrity("page size".into()))?;
    let mut stmt = conn
        .prepare_cached(
            "SELECT key, value, version FROM account_data \
             WHERE account_id = ?1 AND namespace = ?2 AND key > ?3 ORDER BY key LIMIT ?4",
        )
        .map_err(integrity)?;
    let mut one = conn
        .prepare_cached(
            "SELECT value, version FROM account_data \
             WHERE account_id = ?1 AND namespace = ?2 AND key = ?3",
        )
        .map_err(integrity)?;
    let rows: Vec<(String, String, i64)> = match keys {
        None => stmt
            .query_map(
                params![
                    account.as_str(),
                    namespace.as_str(),
                    after.map_or("", DataKey::as_str),
                    lim
                ],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(integrity)?
            .collect::<Result<_, _>>()
            .map_err(integrity)?,
        Some(keys) => {
            let mut wanted: Vec<&DataKey> = keys
                .iter()
                .filter(|k| after.is_none_or(|a| *k > a))
                .collect();
            wanted.sort();
            wanted.dedup();
            let mut out = Vec::with_capacity(limit.min(wanted.len()));
            for k in wanted {
                if out.len() >= limit {
                    break;
                }
                let row: Option<(String, i64)> = one
                    .query_row(
                        params![account.as_str(), namespace.as_str(), k.as_str()],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(integrity)?;
                if let Some((value, v)) = row {
                    out.push((k.as_str().to_owned(), value, v));
                }
            }
            out
        }
    };
    rows.into_iter()
        .map(|(key, value, v)| {
            Ok(DataEntry {
                key: DataKey::parse(&key)
                    .map_err(|_| Fault::Integrity("stored account data key is invalid".into()))?,
                value,
                version: version(v)?,
            })
        })
        .collect()
}

/// `data.setAccount`: one transaction, the caller's own namespace.
pub(super) fn set(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    account: &AccountId,
    input: &SetAccountData,
    now_ms: i64,
) -> Result<Answer, Fault> {
    let intent = input.intent();
    let op = match open(s, scope, era, &intent)? {
        Ok(op) => op,
        Err(a) => return Ok(a),
    };
    let tx = &op.tx;
    let (acc, ns, key) = (
        account.as_str(),
        input.namespace.as_str(),
        input.key.as_str(),
    );
    let current: Option<i64> = tx
        .query_row_cached(
            "SELECT version FROM account_data WHERE account_id = ?1 AND namespace = ?2 AND key = ?3",
            params![acc, ns, key],
            |r| r.get(0),
        )
        .optional()
        .map_err(integrity)?;
    let count: i64 = tx
        .query_row_cached(
            "SELECT count(*) FROM account_data WHERE account_id = ?1 AND namespace = ?2",
            params![acc, ns],
            |r| r.get(0),
        )
        .map_err(integrity)?;
    let last: Option<i64> = tx
        .query_row_cached(
            "SELECT last_version FROM account_data_namespaces WHERE account_id = ?1 AND namespace = ?2",
            params![acc, ns],
            |r| r.get(0),
        )
        .optional()
        .map_err(integrity)?;
    let planned = input.plan(
        current.map(version).transpose()?,
        usize::try_from(count).map_err(|_| Fault::Integrity("key count".into()))?,
        version(last.unwrap_or(0))?,
    );
    let written = match planned {
        Ok(Write::Put(next)) => next,
        _ => DataVersion::ABSENT,
    };
    let result = serde_json::json!({"version": written.to_string()}).to_string();
    let (status, reason) = match planned {
        Ok(_) => (Status::Committed, None),
        Err(r) => (Status::Declined, Some(r)),
    };
    let row = record(
        tx,
        scope,
        era,
        &Entry {
            command: "data.setAccount",
            version: SET_VERSION,
            intent: Some(&intent),
            status,
            reason,
            result: (status == Status::Committed).then_some(result.as_str()),
            subject: Some(acc),
        },
        now_ms / 1000,
    )?;
    let changed = match planned {
        Ok(Write::Put(next)) => {
            let n = i64::try_from(next.get()).map_err(|_| Fault::Integrity("version".into()))?;
            if last.is_none() {
                expect_one(tx.execute_cached(
                    "INSERT INTO account_data_namespaces (account_id, namespace, last_version) \
                     VALUES (?1, ?2, 0)",
                    params![acc, ns],
                ))?;
            }
            expect_one(tx.execute_cached(
                "UPDATE account_data_namespaces SET last_version = ?1 \
                 WHERE account_id = ?2 AND namespace = ?3 AND last_version = ?4",
                params![n, acc, ns, last.unwrap_or(0)],
            ))?;
            let value = input
                .value
                .as_ref()
                .ok_or_else(|| Fault::Integrity("planned account data value".into()))?;
            let sql = if current.is_some() {
                "UPDATE account_data SET value = ?4, version = ?5, updated_at_ms = ?6 \
                 WHERE account_id = ?1 AND namespace = ?2 AND key = ?3"
            } else {
                "INSERT INTO account_data (account_id, namespace, key, value, version, updated_at_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
            };
            expect_one(tx.execute_cached(sql, params![acc, ns, key, value.as_str(), n, now_ms]))?;
            Some(n)
        }
        Ok(Write::Delete) => {
            expect_one(tx.execute_cached(
                "DELETE FROM account_data WHERE account_id = ?1 AND namespace = ?2 AND key = ?3",
                params![acc, ns, key],
            ))?;
            Some(0)
        }
        Ok(Write::Nothing) | Err(_) => None,
    };
    if let Some(v) = changed {
        expect_one(tx.execute_cached(
            "INSERT INTO account_data_changes (key_id, account_id, namespace, key, version, at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![row.key_id, acc, ns, key, v, now_ms],
        ))?;
    }
    op.commit()?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}
