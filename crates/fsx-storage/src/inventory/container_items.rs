// SPDX-License-Identifier: GPL-3.0-only
//! `inventory.grantTo`, `inventory.takeFrom` and the page of
//! `inventory.listContainer`, resource-level, by the receipt
//! algorithm of `identity.rs`.
//!
//! The container is a runtime stash the calling resource defined, or a
//! registered vehicle's trunk or glovebox, created by its first item. A
//! grant spends the resource's hourly budget for the item, the counter
//! `inventory.grant` spends, and issues with the movement reason
//! `grant:<reason>`; a take removes across slots like `inventory.takeItem`
//! with `take:<reason>`. Each steps the container's version once and
//! answers the event for it.

use super::containers::{
    Resolved, event, open_vehicle_part, page_of, shared_stash, stash_row, step, unknown_stash,
    vehicle_part,
};
use super::grants::{disabled, grantable, spend, spent, unknown_item};
use super::{Movement, insert_movement, instances, item_spec, moved, write_changes};
use crate::identity::{Entry, Row, SqliteStorage, commit, receipt, record};
use crate::money::{Begun, begin};
use crate::tx::Transaction;
use fsx_core::containers::{ContainerEvent, ContainerPage};
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::Scope;
use fsx_domain::container_items::{GRANT_TO_VERSION, GrantTo, TAKE_FROM_VERSION, TakeFrom};
use fsx_domain::containers::ContainerRef;
use fsx_domain::inventory::{Change, ContainerVersion, ItemSpec};
use fsx_domain::items::{ItemInstanceId, Metadata};
use fsx_domain::vehicles::VehicleSettings;
use fsx_types::{EraId, ErrorCode, ReceiptReason};
use rusqlite::Connection;

type Applied = (Answer, Vec<ContainerEvent>);

/// The container `r` names for `resource`: its own live runtime stash
/// (`INVALID_ARGUMENT` for an unknown stash, `FORBIDDEN` for a configured
/// one or another resource's) or a registered vehicle's part.
fn own(
    conn: &Connection,
    resource: &str,
    r: &ContainerRef,
    vehicles: Option<&VehicleSettings>,
) -> Result<Result<Resolved, Refusal>, Fault> {
    match r {
        ContainerRef::Vehicle(id, part) => vehicle_part(conn, id, *part, vehicles),
        ContainerRef::Stash(id) => {
            let Some(def) = stash_row(conn, id)? else {
                return Ok(Err(unknown_stash()));
            };
            if def.definer.as_ref().map(|d| d.as_str()) != Some(resource) {
                return Ok(Err(Refusal::new(
                    ErrorCode::Forbidden,
                    "the resource did not define this stash",
                )));
            }
            Ok(Ok(shared_stash(conn, def)?))
        }
        _ => Ok(Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "the container is a stash or a vehicle part",
        ))),
    }
}

/// One page of `inventory.listContainer`.
pub(crate) fn page(
    conn: &Connection,
    resource: &str,
    r: &ContainerRef,
    vehicles: Option<&VehicleSettings>,
    after: u32,
    limit: u32,
    now: i64,
) -> Result<Result<ContainerPage, Refusal>, Fault> {
    match own(conn, resource, r, vehicles)? {
        Ok(resolved) => page_of(conn, &resolved, after, limit, now).map(Ok),
        Err(refusal) => Ok(Err(refusal)),
    }
}

/// The receipt of one call: its command, intent and container.
struct Call<'a> {
    command: &'static str,
    version: &'static str,
    intent: &'a str,
    container: &'a ContainerRef,
    scope: &'a Scope,
    era: &'a EraId,
    now: i64,
}

impl Call<'_> {
    fn record(
        &self,
        tx: &Transaction<'_>,
        outcome: Result<&str, ReceiptReason>,
    ) -> Result<Row, Fault> {
        let entry = Entry {
            command: self.command,
            version: self.version,
            intent: Some(self.intent),
            status: outcome.map_or(Status::Declined, |_| Status::Committed),
            reason: outcome.err(),
            result: outcome.ok(),
            subject: self.container.id(),
        };
        record(tx, self.scope, self.era, &entry, self.now)
    }

    /// `container, itemId, quantity, version` of a result.
    fn result(&self, item: &str, quantity: u32, version: ContainerVersion) -> serde_json::Value {
        let mut container = serde_json::json!({"kind": self.container.kind()});
        if let Some(id) = self.container.id() {
            container["id"] = id.into();
        }
        if let Some(part) = self.container.part() {
            container["part"] = part.as_str().into();
        }
        serde_json::json!({
            "container": container,
            "itemId": item,
            "quantity": quantity,
            "version": version.to_string(),
        })
    }
}

/// Write `changes` into the container, creating a vehicle part's row for
/// its first item: its row ID and next version.
fn change(
    tx: &Transaction<'_>,
    at: &Resolved,
    spec: ItemSpec,
    changes: &[Change],
    now: i64,
) -> Result<(i64, ContainerVersion), Fault> {
    at.contents()
        .after(changes, spec)
        .map_err(|c| Fault::Integrity(format!("planned container change: {}", c.0)))?;
    let created = match (at.held(), at) {
        (
            None,
            Resolved::Vehicle {
                vehicle,
                part,
                empty,
                ..
            },
        ) => Some(open_vehicle_part(tx, vehicle, *part, empty.limits(), now)?),
        _ => None,
    };
    let id = at
        .held()
        .map(|h| h.id)
        .or(created)
        .ok_or_else(|| Fault::Integrity("a changed container has no row".into()))?;
    let version = step(tx, at.held(), created)?;
    Ok((id, version))
}

fn events(at: &Resolved, version: ContainerVersion) -> Vec<ContainerEvent> {
    at.key()
        .map(|k| event(k, version, false))
        .into_iter()
        .collect()
}

/// Durable `inventory.grantTo` under the resource's hourly `budget` for
/// the item.
pub(crate) fn apply_grant_to(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &GrantTo,
    budget: u32,
    now: i64,
) -> Result<Applied, Fault> {
    if !s.modules().inventory {
        return Ok((Err(disabled()), Vec::new()));
    }
    let vehicles = s.vehicles().cloned();
    let intent = input.intent();
    let tx = match begin(s, scope, era, &intent)? {
        Begun::Fresh { tx } => tx,
        Begun::Answered(a) => return Ok((a, Vec::new())),
    };
    let spec = match grantable(&tx, &input.items)? {
        Ok(spec) => spec,
        Err(r) => return Ok((Err(r), Vec::new())),
    };
    let resource = scope.resource.as_str();
    let at = match own(&tx, resource, &input.container, vehicles.as_ref())? {
        Ok(at) => at,
        Err(r) => return Ok((Err(r), Vec::new())),
    };
    let call = Call {
        command: "inventory.grantTo",
        version: GRANT_TO_VERSION,
        intent: &intent,
        container: &input.container,
        scope,
        era,
        now,
    };
    let (row, changed) = granted(&tx, &call, input, &at, spec, budget)?;
    commit(tx)?;
    Ok((Ok(receipt(&scope.operation, &row)?), changed))
}

/// Decide and write a grant inside `tx`.
fn granted(
    tx: &Transaction<'_>,
    call: &Call<'_>,
    input: &GrantTo,
    at: &Resolved,
    spec: ItemSpec,
    budget: u32,
) -> Result<(Row, Vec<ContainerEvent>), Fault> {
    let (scope, now) = (call.scope, call.now);
    let resource = scope.resource.as_str();
    let (item, quantity) = (&input.items.item, input.items.quantity.get());
    let left =
        u64::from(budget).saturating_sub(spent(tx, resource, "grant_items", item.as_str(), now)?);
    let minted = if spec.is_unique() {
        let actor = &scope.actor;
        let seed = instances::seed(actor.kind(), actor.id(), resource, scope.operation.as_str());
        instances::mint_all(&seed, quantity)
    } else {
        Vec::new()
    };
    let changes = match input.items.plan(at.contents(), spec, left, &minted) {
        Err(reason) => return Ok((call.record(tx, Err(reason))?, Vec::new())),
        Ok(changes) => changes,
    };
    let (id, version) = change(tx, at, spec, &changes, now)?;
    let metadata = input.items.metadata.clone().unwrap_or_else(Metadata::empty);
    let mut result = call.result(item.as_str(), quantity, version);
    if spec.is_unique() {
        result["instanceIds"] = ids(&minted);
        result["metadata"] = metadata.value().clone();
    }
    let row = call.record(tx, Ok(&result.to_string()))?;
    instances::create(tx, &minted, item, &metadata, row.key_id)?;
    write_changes(tx, id, &changes)?;
    insert_movement(
        tx,
        &Movement {
            key_id: row.key_id,
            item,
            quantity,
            source: None,
            destination: Some(id),
            reason: Some(&format!("grant:{}", input.items.reason.as_str())),
            grant_key: None,
            instances: &minted,
        },
    )?;
    spend(
        tx,
        row.key_id,
        resource,
        "grant_items",
        item.as_str(),
        quantity,
        now,
    )?;
    Ok((row, events(at, version)))
}

fn ids(instances: &[ItemInstanceId]) -> serde_json::Value {
    instances
        .iter()
        .map(|i| i.as_str())
        .collect::<Vec<_>>()
        .into()
}

/// Durable `inventory.takeFrom`.
pub(crate) fn apply_take_from(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &TakeFrom,
    now: i64,
) -> Result<Applied, Fault> {
    if !s.modules().inventory {
        return Ok((Err(disabled()), Vec::new()));
    }
    let vehicles = s.vehicles().cloned();
    let intent = input.intent();
    let tx = match begin(s, scope, era, &intent)? {
        Begun::Fresh { tx } => tx,
        Begun::Answered(a) => return Ok((a, Vec::new())),
    };
    let Some(spec) = item_spec(&tx, &input.items.item)? else {
        return Ok((Err(unknown_item()), Vec::new()));
    };
    if input.items.metadata.is_some() && !spec.is_unique() {
        return Ok((
            Err(Refusal::new(
                ErrorCode::InvalidArgument,
                "a metadata match needs a unique item",
            )),
            Vec::new(),
        ));
    }
    let resource = scope.resource.as_str();
    let at = match own(&tx, resource, &input.container, vehicles.as_ref())? {
        Ok(at) => at,
        Err(r) => return Ok((Err(r), Vec::new())),
    };
    let call = Call {
        command: "inventory.takeFrom",
        version: TAKE_FROM_VERSION,
        intent: &intent,
        container: &input.container,
        scope,
        era,
        now,
    };
    let (row, changed) = taken(&tx, &call, input, &at, spec)?;
    commit(tx)?;
    Ok((Ok(receipt(&scope.operation, &row)?), changed))
}

/// Decide and write a take inside `tx`.
fn taken(
    tx: &Transaction<'_>,
    call: &Call<'_>,
    input: &TakeFrom,
    at: &Resolved,
    spec: ItemSpec,
) -> Result<(Row, Vec<ContainerEvent>), Fault> {
    let (item, quantity) = (&input.items.item, input.items.quantity.get());
    let pattern = input.items.metadata.as_ref();
    let matching = super::capacity::matching(tx, at.contents(), item, pattern)?;
    let planned = input.plan(at.contents(), |st| {
        pattern.is_none() || st.instance.as_ref().is_some_and(|i| matching.contains(i))
    });
    let changes = match planned {
        Err(reason) => return Ok((call.record(tx, Err(reason))?, Vec::new())),
        Ok(changes) => changes,
    };
    let (id, version) = change(tx, at, spec, &changes, call.now)?;
    let ended = moved(&changes);
    let mut result = call.result(item.as_str(), quantity, version);
    if !ended.is_empty() {
        result["instanceIds"] = ids(&ended);
    }
    let row = call.record(tx, Ok(&result.to_string()))?;
    write_changes(tx, id, &changes)?;
    insert_movement(
        tx,
        &Movement {
            key_id: row.key_id,
            item,
            quantity,
            source: Some(id),
            destination: None,
            reason: Some(&format!("take:{}", input.items.reason.as_str())),
            grant_key: None,
            instances: &ended,
        },
    )?;
    instances::end(tx, &ended, row.key_id)?;
    Ok((row, events(at, version)))
}

/// The container a resource-level receipt `r` of key `k` names is `c`: the
/// resource's own runtime stash or a vehicle's part.
macro_rules! names_container {
    () => {
        "(r.pruned_at IS NOT NULL OR ( \
           c.kind = json_extract(r.intent, '$[2][0]') \
           AND coalesce(c.stash_id, c.vehicle_id) = json_extract(r.intent, '$[2][1]') \
           AND c.part IS json_extract(r.intent, '$[2][2]'))) \
         AND (c.kind = 'vehicle' OR (c.kind = 'stash' AND EXISTS (SELECT 1 FROM stashes st \
           WHERE st.stash_id = c.stash_id AND st.resource = k.resource)))"
    };
}

/// Independent checks for `fsx-server reconcile`.
pub(crate) const CHECKS: &[(&str, &str)] = &[
    (
        // A grant into a container is one movement without a source into
        // the container its intent names, and one spend of the item's
        // budget.
        "containerGrantsMatchTheirMovements",
        concat!(
            "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
             JOIN operation_keys k ON k.key_id = r.key_id \
             WHERE r.command = 'inventory.grantTo' AND r.status = 'committed' AND ( \
               k.actor_id IS NOT 'resource:' || k.resource \
               OR (SELECT count(*) FROM stock_movements m WHERE m.key_id = r.key_id) <> 1 \
               OR (SELECT count(*) FROM grant_spends g WHERE g.key_id = r.key_id) <> 1 \
               OR NOT EXISTS (SELECT 1 FROM stock_movements m \
                 JOIN containers c ON c.container_id = m.destination_id \
                 JOIN grant_spends g ON g.key_id = m.key_id \
                 WHERE m.key_id = r.key_id AND m.source_id IS NULL AND m.grant_key IS NULL \
                 AND m.reason GLOB 'grant:?*' AND g.budget = 'grant_items' \
                 AND g.resource = k.resource AND g.subject = m.item_id \
                 AND g.quantity = m.quantity AND ",
            names_container!(),
            " AND (r.pruned_at IS NOT NULL OR ( \
                   m.item_id = json_extract(r.intent, '$[3]') \
                   AND m.quantity = json_extract(r.intent, '$[4]') \
                   AND m.reason = 'grant:' || json_extract(r.intent, '$[6]'))))) \
             ORDER BY r.sequence"
        ),
    ),
    (
        // A take from a container is one movement without a destination
        // out of the container its intent names.
        "containerTakesMatchTheirMovements",
        concat!(
            "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
             JOIN operation_keys k ON k.key_id = r.key_id \
             WHERE r.command = 'inventory.takeFrom' AND r.status = 'committed' AND ( \
               k.actor_id IS NOT 'resource:' || k.resource \
               OR (SELECT count(*) FROM stock_movements m WHERE m.key_id = r.key_id) <> 1 \
               OR NOT EXISTS (SELECT 1 FROM stock_movements m \
                 JOIN containers c ON c.container_id = m.source_id \
                 WHERE m.key_id = r.key_id AND m.destination_id IS NULL AND m.grant_key IS NULL \
                 AND m.reason GLOB 'take:?*' AND ",
            names_container!(),
            " AND (r.pruned_at IS NOT NULL OR ( \
                   m.item_id = json_extract(r.intent, '$[3]') \
                   AND m.quantity = json_extract(r.intent, '$[4]') \
                   AND m.reason = 'take:' || json_extract(r.intent, '$[5]'))))) \
             ORDER BY r.sequence"
        ),
    ),
];
