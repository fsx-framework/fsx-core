// SPDX-License-Identifier: GPL-3.0-only
//! The exact inputs of `vehicle.transferAny` and `vehicle.registerAny`, the
//! resource-level vehicle calls for owners who may be offline.

use crate::vehicles::{
    character, class, expected, fields, group_owner, invalid, model, plate, props, recipient,
    stored, string, vehicle_id,
};
use fsx_core::executor::VehicleCommand;
use fsx_core::outcome::Refusal;
use fsx_core::storage::VehicleChange;
use fsx_domain::groups::StaffReason;
use fsx_domain::vehicles::VehicleOwner;
use fsx_domain::vehicles_ext::{RegisterAny, RegisterBudget, TransferAny};
use fsx_protocol::Object;
use fsx_types::{OperationId, ResourceName};

pub(crate) fn transfer(input: &Object) -> Result<VehicleChange, Refusal> {
    fields(
        input,
        &[
            "vehicleId",
            "toCharacterId",
            "toGroupId",
            "minGrade",
            "expectedVersion",
            "reason",
        ],
        &["vehicleId", "expectedVersion", "reason"],
    )?;
    Ok(VehicleChange::TransferAny(TransferAny {
        vehicle: vehicle_id(input)?,
        to: recipient(input)?,
        expected: expected(input)?,
        reason: string(input, "reason")
            .and_then(|r| StaffReason::parse(r).ok())
            .ok_or_else(|| invalid("reason must be 1-64 characters of a-z 0-9 . _ -"))?,
    }))
}

/// The budget is filled in by `vehicles::resolve`.
pub(crate) fn register(
    resource: ResourceName,
    input: &Object,
    operation: OperationId,
) -> Result<VehicleCommand, Refusal> {
    fields(
        input,
        &[
            "characterId",
            "groupId",
            "minGrade",
            "model",
            "plate",
            "props",
            "class",
            "stored",
        ],
        &["model"],
    )?;
    let owner = match (
        character(input, "characterId")?,
        group_owner(input, "groupId")?,
    ) {
        (Some(c), None) => VehicleOwner::Character(c),
        (None, Some((group, min_grade))) => VehicleOwner::Group { group, min_grade },
        _ => return Err(invalid("give exactly one of characterId and groupId")),
    };
    Ok(VehicleCommand::RegisterAny {
        resource,
        operation,
        input: RegisterAny {
            owner,
            model: model(input)?,
            plate: input.get("plate").map(|_| plate(input)).transpose()?,
            props: props(input)?,
            class: class(input)?,
            stored: stored(input)?,
        },
        budget: RegisterBudget::per_model(0),
    })
}
