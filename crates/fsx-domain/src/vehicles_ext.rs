// SPDX-License-Identifier: GPL-3.0-only
//! Vehicle record operations: a new plate, deregistration and the restart
//! policy for vehicles left out. The resource's grant is the authority for a
//! plate change and a deregistration, as for props.

use crate::vehicles::{Plate, Vehicle, VehicleId, VehicleVersion, decide};
use fsx_types::ReceiptReason;

/// Command schema versions recorded in receipts.
pub const PLATE_VERSION: &str = "1.0";
pub const DEREGISTER_VERSION: &str = "1.0";
pub const RESTART_VERSION: &str = "1.0";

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
