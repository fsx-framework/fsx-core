// SPDX-License-Identifier: GPL-3.0-only
//! Durable `vehicle.register` and `vehicle.registerAny`
//! in SQLite, by the receipt algorithm of `identity.rs`.
//!
//! Both decide in this order: `RECIPIENT_UNAVAILABLE` for an owner that
//! does not exist, `BUDGET_EXCEEDED` past the resource's hour,
//! `SLOT_TAKEN` for a wanted plate another registered vehicle holds, then
//! `LIMIT_EXCEEDED` when the pattern has no free plate in reach. A commit
//! writes the vehicle, its first journal row and one budget spend, counted
//! under the model or, for the resource's `*` budget, under `*`. Both calls
//! share those counters.

use crate::identity::{Entry, Key, Row, SqliteStorage, commit, receipt, record_key_by};
use crate::inventory::grants::{Begun, begin, spend, spent};
use crate::tx::Transaction;
use crate::vehicles::{derive, disabled, insert, owner_exists, placement, registered_json, taken};
use fsx_core::outcome::{Answer, Fault, Status};
use fsx_core::storage::Scope;
use fsx_core::vehicles::VehicleEvent;
use fsx_domain::vehicles::{
    Keys, Model, Plate, Props, REGISTER_VERSION, RegisterVehicle, Stored, Vehicle, VehicleClass,
    VehicleOwner, VehicleSettings, VehicleVersion,
};
use fsx_domain::vehicles_ext::{REGISTER_ANY_VERSION, RegisterAny, RegisterBudget};
use fsx_types::{EraId, ReceiptReason};

/// A registration as either command decides it.
struct Registration<'a> {
    command: &'static str,
    version: &'static str,
    intent: &'a str,
    owner: VehicleOwner,
    model: &'a Model,
    plate: Option<&'a Plate>,
    props: Option<&'a Props>,
    class: VehicleClass,
    stored: Stored,
    budget: RegisterBudget,
}

impl Registration<'_> {
    fn record(
        &self,
        tx: &Transaction<'_>,
        scope: &Scope,
        era: &EraId,
        outcome: Result<&str, ReceiptReason>,
        now: i64,
    ) -> Result<Row, Fault> {
        let entry = Entry {
            command: self.command,
            version: self.version,
            intent: Some(self.intent),
            status: outcome.map_or(Status::Declined, |_| Status::Committed),
            reason: outcome.err(),
            result: outcome.ok(),
            subject: Some(self.owner.id()),
        };
        record_key_by(tx, Key::of(scope), era, &entry, None, now)
    }

    /// The new vehicle, or why there is none.
    fn plan(
        &self,
        tx: &Transaction<'_>,
        settings: &VehicleSettings,
        scope: &Scope,
        now: i64,
    ) -> Result<Result<Vehicle, ReceiptReason>, Fault> {
        if !owner_exists(tx, &self.owner)? {
            return Ok(Err(ReceiptReason::RecipientUnavailable));
        }
        let resource = scope.resource.as_str();
        let subject = self.budget.subject(self.model);
        let used = spent(tx, resource, "register_vehicles", subject, now)?;
        if used + 1 > u64::from(self.budget.limit) {
            return Ok(Err(ReceiptReason::BudgetExceeded));
        }
        if let Some(p) = self.plate
            && taken(tx, "plate", p.as_str())?
        {
            return Ok(Err(ReceiptReason::SlotTaken));
        }
        let seed = crate::inventory::instances::seed(
            scope.actor.kind(),
            scope.actor.id(),
            resource,
            scope.operation.as_str(),
        );
        let Some((id, plate, vin)) = derive(tx, settings, &seed, self.plate)? else {
            return Ok(Err(ReceiptReason::LimitExceeded));
        };
        Ok(Ok(Vehicle {
            id,
            model: self.model.clone(),
            plate,
            vin,
            owner: self.owner.clone(),
            keys: Keys::default(),
            stored: self.stored.clone(),
            class: self.class.clone(),
            props: self.props.cloned().unwrap_or_else(Props::empty),
            version: VehicleVersion::FIRST,
        }))
    }

    /// Decide and write inside `tx`: the receipt row and, for a new
    /// vehicle, its event.
    fn apply(
        &self,
        tx: &Transaction<'_>,
        settings: &VehicleSettings,
        scope: &Scope,
        era: &EraId,
        now: i64,
    ) -> Result<(Row, Vec<VehicleEvent>), Fault> {
        let v = match self.plan(tx, settings, scope, now)? {
            Err(reason) => {
                let row = self.record(tx, scope, era, Err(reason), now)?;
                return Ok((row, Vec::new()));
            }
            Ok(v) => v,
        };
        let result = registered_json(&v).to_string();
        let row = self.record(tx, scope, era, Ok(&result), now)?;
        insert(tx, &v, row.key_id, now)?;
        spend(
            tx,
            row.key_id,
            scope.resource.as_str(),
            "register_vehicles",
            self.budget.subject(self.model),
            1,
            now,
        )?;
        Ok((row, vec![VehicleEvent::of(&v)]))
    }
}

/// Durable `vehicle.register` by the character in `scope`, under the
/// resource's hourly `budget`.
pub(crate) fn register(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &RegisterVehicle,
    budget: RegisterBudget,
    now: i64,
) -> Result<(Answer, Vec<VehicleEvent>), Fault> {
    let Some(settings) = s.vehicles().cloned() else {
        return Ok((Err(disabled()), Vec::new()));
    };
    let intent = input.intent();
    let (tx, actor) = match begin(s, scope, era, &intent, "vehicle.register")? {
        Begun::Go { tx, actor } => (tx, actor),
        Begun::Done(a) => return Ok((a, Vec::new())),
    };
    // After the receipt lookup: a stored outcome answers even if the
    // configuration changed since.
    let (class, stored) = match placement(&settings, input.class.as_ref(), input.stored.as_ref()) {
        Ok(p) => p,
        Err(r) => return Ok((Err(r), Vec::new())),
    };
    let new = Registration {
        command: "vehicle.register",
        version: REGISTER_VERSION,
        intent: &intent,
        owner: input.owner(&actor),
        model: &input.model,
        plate: None,
        props: input.props.as_ref(),
        class,
        stored,
        budget,
    };
    let (row, events) = new.apply(&tx, &settings, scope, era, now)?;
    commit(tx)?;
    Ok((Ok(receipt(&scope.operation, &row)?), events))
}

/// Durable `vehicle.registerAny`, resource-level: for any character or
/// group, with the plate wanted.
pub(crate) fn register_any(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &RegisterAny,
    budget: RegisterBudget,
    now: i64,
) -> Result<(Answer, Vec<VehicleEvent>), Fault> {
    let Some(settings) = s.vehicles().cloned() else {
        return Ok((Err(disabled()), Vec::new()));
    };
    let intent = input.intent();
    let tx = match crate::money::begin(s, scope, era, &intent)? {
        crate::money::Begun::Fresh { tx } => tx,
        crate::money::Begun::Answered(a) => return Ok((a, Vec::new())),
    };
    let (class, stored) = match placement(&settings, input.class.as_ref(), input.stored.as_ref()) {
        Ok(p) => p,
        Err(r) => return Ok((Err(r), Vec::new())),
    };
    let new = Registration {
        command: "vehicle.registerAny",
        version: REGISTER_ANY_VERSION,
        intent: &intent,
        owner: input.owner.clone(),
        model: &input.model,
        plate: input.plate.as_ref(),
        props: input.props.as_ref(),
        class,
        stored,
        budget,
    };
    let (row, events) = new.apply(&tx, &settings, scope, era, now)?;
    commit(tx)?;
    Ok((Ok(receipt(&scope.operation, &row)?), events))
}
