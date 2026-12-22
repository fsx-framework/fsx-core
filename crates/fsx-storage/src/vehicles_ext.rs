// SPDX-License-Identifier: GPL-3.0-only
//! Vehicle record operations in SQLite: the owner and out listings, the
//! deregistration check and the restart policy.
//!
//! The restart policy runs once per startup, before the executor, with the
//! world lock held: under `store` or `impound`, every registered vehicle
//! left `out` moves to the garage it was last stored in (or the default
//! garage when that one is no longer configured) or to the impound. The
//! run is one durable operation: one committed `vehicle.restart` receipt
//! under the reserved actor `vehicles:restart:<now ms>` and the operator
//! resource, and one `restart` journal row per vehicle it moved, each a
//! version step. A run that moves nothing writes nothing.

use crate::StorageError;
use crate::cached::Cached;
use crate::identity::{Entry, Key, integrity, record_key};
use crate::inventory::issue::OPERATOR;
use crate::tx::Transaction;
use crate::vehicles::{COLUMNS, journal, row, vehicle, write};
use fsx_core::outcome::{Fault, Status};
use fsx_core::vehicles::VehicleQuery;
use fsx_domain::vehicles::{Stored, Vehicle, VehicleId, VehicleSettings};
use fsx_domain::vehicles_ext::{OutOnRestart, RESTART_VERSION};
use fsx_types::{EraId, OperationId};
use rusqlite::{Connection, params};

/// Whether a vehicle's trunk or glovebox holds items.
pub(crate) fn parts_hold_items(conn: &Connection, id: &VehicleId) -> Result<bool, Fault> {
    conn.query_row_cached(
        "SELECT EXISTS (SELECT 1 FROM item_stacks s JOIN containers c \
         ON c.container_id = s.container_id WHERE c.kind = 'vehicle' AND c.vehicle_id = ?1)",
        [id.as_str()],
        |r| r.get(0),
    )
    .map_err(integrity)
}

/// One page of `query` in ID order after `after`.
pub(crate) fn page(
    conn: &Connection,
    query: &VehicleQuery,
    after: Option<&VehicleId>,
    limit: u32,
) -> Result<Vec<Vehicle>, Fault> {
    let after = after.map_or("", VehicleId::as_str);
    let (filter, owner) = match query {
        VehicleQuery::Character(c) => ("owner_kind = 'character' AND owner_id = ?3", c.as_str()),
        VehicleQuery::Group(g) => ("owner_kind = 'group' AND owner_id = ?3", g.as_str()),
        VehicleQuery::Out => ("stored = 'out' AND ?3 = ''", ""),
    };
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {COLUMNS} AND {filter} AND vehicle_id > ?1 ORDER BY vehicle_id LIMIT ?2"
        ))
        .map_err(integrity)?;
    let rows = stmt
        .query_map(params![after, limit, owner], row)
        .map_err(integrity)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(integrity)?;
    rows.into_iter().map(|r| vehicle(conn, r)).collect()
}

/// What a restart run did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Restarted {
    /// Vehicles moved, each with where it went.
    pub moved: Vec<(VehicleId, Stored)>,
    /// The run's receipt sequence, when it moved any.
    pub sequence: Option<u64>,
}

/// Where `store` puts a vehicle: the garage of its last stored change
/// before it went out, while configured, else the default garage.
fn last_garage(
    conn: &Connection,
    settings: &VehicleSettings,
    id: &VehicleId,
) -> Result<Stored, Fault> {
    let last: Option<String> = conn
        .query_row_cached(
            "SELECT stored FROM vehicle_changes WHERE vehicle_id = ?1 AND stored GLOB 'garage:*' \
             ORDER BY version DESC LIMIT 1",
            [id.as_str()],
            |r| r.get(0),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e),
        })
        .map_err(integrity)?;
    Ok(last
        .and_then(|s| Stored::parse(&s).ok())
        .filter(|s| settings.knows(s))
        .unwrap_or_else(|| settings.default_stored()))
}

/// The run's operation ID: SHA-256 over its start, in `era`.
fn operation(era: &EraId, now_ms: i64) -> Result<OperationId, Fault> {
    let start = now_ms.to_string();
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for part in ["fsx-vehicles-restart", start.as_str()] {
        ctx.update(&(part.len() as u64).to_be_bytes());
        ctx.update(part.as_bytes());
    }
    let hex: String = ctx
        .finish()
        .as_ref()
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect();
    OperationId::parse(&format!("op.{}.{hex}", era.as_str()))
        .map_err(|e| Fault::Integrity(format!("restart operation ID: {e}")))
}

/// Apply `policy` to every vehicle left out, inside the caller's
/// transaction (the caller holds the world lock and commits).
pub fn apply_restart_policy(
    tx: &Transaction<'_>,
    era: &EraId,
    settings: &VehicleSettings,
    policy: OutOnRestart,
    now_ms: i64,
) -> Result<Restarted, StorageError> {
    let fault = |f: Fault| StorageError::Failed(f.to_string());
    if policy == OutOnRestart::Keep {
        return Ok(Restarted::default());
    }
    let mut out = Vec::new();
    let mut after: Option<VehicleId> = None;
    loop {
        let page = page(tx, &VehicleQuery::Out, after.as_ref(), 256).map_err(fault)?;
        let Some(last) = page.last() else { break };
        after = Some(last.id.clone());
        out.extend(page);
    }
    if out.is_empty() {
        return Ok(Restarted::default());
    }
    let now = now_ms.div_euclid(1000);
    let mut planned = Vec::with_capacity(out.len());
    for v in &out {
        let to = match policy {
            OutOnRestart::Impound => Stored::Impound,
            _ => last_garage(tx, settings, &v.id).map_err(fault)?,
        };
        planned.push(to);
    }
    let moved: Vec<serde_json::Value> = out
        .iter()
        .zip(&planned)
        .map(|(v, to)| serde_json::json!({"vehicleId": v.id.as_str(), "stored": to.to_string()}))
        .collect();
    let result = serde_json::json!({"policy": policy.as_str(), "moved": moved.len()}).to_string();
    let intent = format!(
        "[\"vehicle.restart\",\"{RESTART_VERSION}\",\"{}\",\"{now_ms}\"]",
        policy.as_str()
    );
    let actor = format!("vehicles:restart:{now_ms}");
    let op = operation(era, now_ms).map_err(fault)?;
    let row = record_key(
        tx,
        Key {
            kind: "account",
            actor: &actor,
            resource: OPERATOR,
            operation: op.as_str(),
        },
        era,
        &Entry {
            command: "vehicle.restart",
            version: RESTART_VERSION,
            intent: Some(&intent),
            status: Status::Committed,
            reason: None,
            result: Some(&result),
            subject: Some(policy.as_str()),
        },
        now,
    )
    .map_err(fault)?;
    let mut done = Restarted::default();
    for (v, to) in out.iter().zip(planned) {
        let mut next = v.clone();
        next.version = v
            .version
            .next()
            .ok_or_else(|| StorageError::Failed("a vehicle version is full".into()))?;
        next.stored = to.clone();
        write(tx, v, &next, false, now).map_err(fault)?;
        journal(tx, &next, row.key_id, "restart", now).map_err(fault)?;
        done.moved.push((v.id.clone(), to));
    }
    tx.execute_cached(
        "INSERT INTO audit_events (sequence, action, subject, at) VALUES (NULL, ?1, ?2, ?3)",
        params![
            "vehicles.restart",
            format!("{}:{}", policy.as_str(), done.moved.len()),
            now
        ],
    )
    .map_err(|e| StorageError::failed("restart audit", e))?;
    done.sequence = u64::try_from(row.sequence).ok();
    Ok(done)
}

impl crate::identity::SqliteStorage {
    /// Apply `[vehicles] out_on_restart` once at startup, before the
    /// executor, as one durable transaction.
    pub fn restart_vehicles(
        &mut self,
        era: &EraId,
        policy: OutOnRestart,
        now_ms: i64,
    ) -> Result<Restarted, StorageError> {
        let Some(settings) = self.vehicles().cloned() else {
            return Ok(Restarted::default());
        };
        if policy == OutOnRestart::Keep {
            return Ok(Restarted::default());
        }
        let tx = match self.begin() {
            Ok(Ok(tx)) => tx,
            Ok(Err(r)) => return Err(StorageError::Failed(r.message.into())),
            Err(f) => return Err(StorageError::Failed(f.to_string())),
        };
        let done = apply_restart_policy(&tx, era, &settings, policy, now_ms)?;
        if done.moved.is_empty() {
            return Ok(done);
        }
        crate::identity::commit(tx).map_err(|f| StorageError::Failed(f.to_string()))?;
        Ok(done)
    }
}
