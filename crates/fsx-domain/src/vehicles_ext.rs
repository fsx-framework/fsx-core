// SPDX-License-Identifier: GPL-3.0-only
//! Vehicle record operations: a new plate, deregistration and the restart
//! policy for vehicles left out; and the resource-level transfer and
//! registration. The resource's grant is the authority for each, as for
//! props.

use crate::groups::StaffReason;
use crate::vehicles::{
    Model, Plate, Props, Stored, Vehicle, VehicleClass, VehicleId, VehicleOwner, VehicleVersion,
    decide,
};
use fsx_types::ReceiptReason;

/// Command schema versions recorded in receipts.
pub const PLATE_VERSION: &str = "1.0";
pub const DEREGISTER_VERSION: &str = "1.0";
pub const RESTART_VERSION: &str = "1.0";
pub const TRANSFER_ANY_VERSION: &str = "1.0";
pub const REGISTER_ANY_VERSION: &str = "1.0";

/// Validated `vehicle.setPlate` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetPlate {
    pub vehicle: VehicleId,
    pub plate: Plate,
    pub expected: VehicleVersion,
}

impl SetPlate {
    pub fn intent(&self) -> String {
        format!(
            "[\"vehicle.setPlate\",\"{PLATE_VERSION}\",\"{}\",\"{}\",\"{}\"]",
            self.vehicle.as_str(),
            self.plate.as_str(),
            self.expected
        )
    }

    /// `STATE_CHANGED` for a stale version or the plate it already has,
    /// then `SLOT_TAKEN` when another registered vehicle holds the plate.
    pub fn plan(&self, vehicle: &Vehicle, taken: bool) -> Result<VehicleVersion, ReceiptReason> {
        let next = decide(vehicle, self.expected, true)?;
        if vehicle.plate == self.plate {
            return Err(ReceiptReason::StateChanged);
        }
        if taken {
            return Err(ReceiptReason::SlotTaken);
        }
        Ok(next)
    }
}

/// Validated `vehicle.deregister` input: a soft delete. The vehicle and
/// its journal stay; it leaves every listing and its plate is freed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deregister {
    pub vehicle: VehicleId,
    pub expected: VehicleVersion,
}

impl Deregister {
    pub fn intent(&self) -> String {
        format!(
            "[\"vehicle.deregister\",\"{DEREGISTER_VERSION}\",\"{}\",\"{}\"]",
            self.vehicle.as_str(),
            self.expected
        )
    }

    /// `STATE_CHANGED` for a stale version, `POLICY_DENIED` while its trunk
    /// or glovebox holds items.
    pub fn plan(
        &self,
        vehicle: &Vehicle,
        holds_items: bool,
    ) -> Result<VehicleVersion, ReceiptReason> {
        decide(vehicle, self.expected, !holds_items)
    }
}

/// The owner inside an intent tuple: `"kind",minGrade`, the grade `null`
/// for a character.
fn owner_tail(owner: &VehicleOwner) -> String {
    let grade = owner
        .min_grade()
        .map_or_else(|| "null".into(), |g| g.get().to_string());
    format!("\"{}\",{grade}", owner.kind())
}

/// Validated `vehicle.transferAny` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferAny {
    pub vehicle: VehicleId,
    pub to: VehicleOwner,
    pub expected: VehicleVersion,
    pub reason: StaffReason,
}

impl TransferAny {
    /// `vehicleId, to, expectedVersion, ownerKind, minGrade, reason`: the
    /// first four at the places of `vehicle.transfer`'s tuple.
    pub fn intent(&self) -> String {
        format!(
            "[\"vehicle.transferAny\",\"{TRANSFER_ANY_VERSION}\",\"{}\",\"{}\",\"{}\",{},\"{}\"]",
            self.vehicle.as_str(),
            self.to.id(),
            self.expected,
            owner_tail(&self.to),
            self.reason.as_str()
        )
    }

    /// `STATE_CHANGED` for a stale version, `RECIPIENT_UNAVAILABLE` for a
    /// new owner that does not exist or already owns it. The keys are
    /// cleared.
    pub fn plan(
        &self,
        vehicle: &Vehicle,
        recipient_active: bool,
    ) -> Result<VehicleVersion, ReceiptReason> {
        let next = decide(vehicle, self.expected, true)?;
        if !recipient_active || self.to == vehicle.owner {
            return Err(ReceiptReason::RecipientUnavailable);
        }
        Ok(next)
    }
}

/// What a resource may register an hour: `vehicles_per_hour` for the model,
/// or its `*` entry, one total for every model without an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegisterBudget {
    pub limit: u32,
    pub total: bool,
}

impl RegisterBudget {
    /// The subject a total is counted under. No model is named so.
    pub const TOTAL: &'static str = "*";

    pub const fn per_model(limit: u32) -> RegisterBudget {
        RegisterBudget {
            limit,
            total: false,
        }
    }

    pub const fn total(limit: u32) -> RegisterBudget {
        RegisterBudget { limit, total: true }
    }

    /// The subject a registration of `model` counts under.
    pub fn subject(self, model: &Model) -> &str {
        if self.total {
            RegisterBudget::TOTAL
        } else {
            model.as_str()
        }
    }
}

/// Validated `vehicle.registerAny` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisterAny {
    pub owner: VehicleOwner,
    pub model: Model,
    /// The plate wanted; one from the pattern when absent.
    pub plate: Option<Plate>,
    pub props: Option<Props>,
    pub class: Option<VehicleClass>,
    pub stored: Option<Stored>,
}

impl RegisterAny {
    /// `ownerId, model, props, class, stored, ownerKind, minGrade, plate`,
    /// each optional one `null` when absent: the first five at the places
    /// of `vehicle.register`'s tuple.
    pub fn intent(&self) -> String {
        let text = |s: Option<String>| s.map_or_else(|| "null".into(), |s| format!("\"{s}\""));
        format!(
            "[\"vehicle.registerAny\",\"{REGISTER_ANY_VERSION}\",\"{}\",\"{}\",{},{},{},{},{}]",
            self.owner.id(),
            self.model.as_str(),
            self.props.as_ref().map_or("null", Props::as_str),
            text(self.class.as_ref().map(|c| c.as_str().to_owned())),
            text(self.stored.as_ref().map(Stored::to_string)),
            owner_tail(&self.owner),
            text(self.plate.as_ref().map(|p| p.as_str().to_owned())),
        )
    }
}

/// `[vehicles] out_on_restart`: what startup does with vehicles left `out`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum OutOnRestart {
    /// Leave them out (the default).
    #[default]
    Keep,
    /// Back to the garage each was last stored in, or the default garage.
    Store,
    /// To the impound.
    Impound,
}

impl OutOnRestart {
    pub fn parse(text: &str) -> Option<OutOnRestart> {
        match text {
            "keep" => Some(OutOnRestart::Keep),
            "store" => Some(OutOnRestart::Store),
            "impound" => Some(OutOnRestart::Impound),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            OutOnRestart::Keep => "keep",
            OutOnRestart::Store => "store",
            OutOnRestart::Impound => "impound",
        }
    }
}
