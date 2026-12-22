// SPDX-License-Identifier: GPL-3.0-only
//! Vehicles on the executor: the `vehicle.changed` event, the wire form of a
//! vehicle and the paging of `vehicle.list`.
//!
//! A `vehicle.list` page holds the actor's owned and keyed vehicles in ID
//! order; its cursor binds the actor and continues after the last returned
//! ID, so a vehicle registered or transferred between pages shifts the
//! listing like the open-drop listing. Resources follow `vehicle.changed`
//! instead of rereading.

use crate::executor::Response;
use crate::outcome::{Fault, Refusal};
use crate::recent::digest16;
use crate::storage::Storage;
use fsx_domain::groups::GroupId;
use fsx_domain::vehicles::{Plate, Stored, Vehicle, VehicleId, VehicleOwner, VehicleVersion};
use fsx_types::{CharacterId, ErrorCode};
use serde_json::{Value, json};

/// Vehicles per `vehicle.list` page: each carries up to 4 KiB of props, so
/// a page of 8 stays well under the negotiated frame floor.
pub const PAGE: u32 = 8;

/// How `vehicle.get` names a vehicle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VehicleLookup {
    Id(VehicleId),
    Plate(Plate),
}

/// Which vehicles `vehicles.listByOwner` and `vehicles.listOut` page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VehicleQuery {
    /// A character's owned vehicles.
    Character(CharacterId),
    /// A group's vehicles, at any minimum grade.
    Group(GroupId),
    /// Every registered vehicle that is `out`.
    Out,
}

impl VehicleQuery {
    fn binding(&self) -> String {
        match self {
            VehicleQuery::Character(c) => format!("character\u{0}{c}"),
            VehicleQuery::Group(g) => format!("group\u{0}{g}"),
            VehicleQuery::Out => "out".into(),
        }
    }
}

/// One changed vehicle, after commit (`vehicle.changed`). A deregistered
/// vehicle's event says so.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VehicleEvent {
    pub id: VehicleId,
    pub version: VehicleVersion,
    pub stored: Stored,
    pub owner: VehicleOwner,
    pub plate: Plate,
    pub deregistered: bool,
}

impl VehicleEvent {
    pub fn of(v: &Vehicle) -> VehicleEvent {
        VehicleEvent {
            id: v.id.clone(),
            version: v.version,
            stored: v.stored.clone(),
            owner: v.owner.clone(),
            plate: v.plate.clone(),
            deregistered: false,
        }
    }

    /// The wire form inside a `vehicles` frame: `ownerKind`, `minGrade`
    /// for a group owner, `plate`, and `deregistered` only when true.
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "vehicleId": self.id.as_str(),
            "version": self.version.to_string(),
            "stored": self.stored.to_string(),
            "owner": self.owner.id(),
            "ownerKind": self.owner.kind(),
            "plate": self.plate.as_str(),
        });
        if let Some(g) = self.owner.min_grade() {
            v["minGrade"] = g.get().into();
        }
        if self.deregistered {
            v["deregistered"] = true.into();
        }
        v
    }
}

/// A vehicle as `vehicle.get` and `vehicle.list` show it.
pub fn vehicle_json(v: &Vehicle) -> Value {
    let mut out = json!({
        "vehicleId": v.id.as_str(),
        "model": v.model.as_str(),
        "plate": v.plate.as_str(),
        "vin": v.vin.as_str(),
        "owner": v.owner.id(),
        "ownerKind": v.owner.kind(),
        "keys": v.keys.holders().iter().map(CharacterId::as_str).collect::<Vec<_>>(),
        "stored": v.stored.to_string(),
        "class": v.class.as_str(),
        "props": v.props.value(),
        "version": v.version.to_string(),
    });
    if let Some(g) = v.owner.min_grade() {
        out["minGrade"] = g.get().into();
    }
    out
}

fn stale() -> Response {
    Response::Refused(Refusal::new(
        ErrorCode::StaleCursor,
        "the cursor is not current; start a fresh listing",
    ))
}

fn binding(character: &CharacterId) -> String {
    digest16(&format!("vehicle.list\u{0}{character}"))
}

/// One page of the character's owned and keyed vehicles after `cursor`
/// (`k1-<lastId>-<binding>`).
pub(crate) fn list<S: Storage>(
    storage: &mut S,
    character: &CharacterId,
    cursor: Option<&str>,
) -> Result<Response, Fault> {
    let binding = binding(character);
    let after = match cursor {
        None => None,
        Some(c) => {
            let parsed = c
                .strip_prefix("k1-")
                .and_then(|rest| rest.rsplit_once('-'))
                .filter(|(_, bound)| *bound == binding)
                .and_then(|(id, _)| VehicleId::parse(id).ok());
            match parsed {
                Some(id) => Some(id),
                None => return Ok(stale()),
            }
        }
    };
    let mut items = match storage.vehicles_page(character, after.as_ref(), PAGE + 1)? {
        Ok(items) => items,
        Err(r) => return Ok(Response::Refused(r)),
    };
    let next = if items.len() > PAGE as usize {
        items.truncate(PAGE as usize);
        items.last().map(|v| format!("k1-{}-{binding}", v.id))
    } else {
        None
    };
    Ok(Response::Vehicles { items, next })
}

/// One page of `query` after `cursor` (`k1-<lastId>-<binding>`), for a
/// resource-level read.
pub(crate) fn list_by<S: Storage>(
    storage: &mut S,
    query: &VehicleQuery,
    cursor: Option<&str>,
) -> Result<Response, Fault> {
    let binding = digest16(&format!("vehicles.list\u{0}{}", query.binding()));
    let after = match cursor {
        None => None,
        Some(c) => match c
            .strip_prefix("k1-")
            .and_then(|rest| rest.rsplit_once('-'))
            .filter(|(_, bound)| *bound == binding)
            .and_then(|(id, _)| VehicleId::parse(id).ok())
        {
            Some(id) => Some(id),
            None => return Ok(stale()),
        },
    };
    let mut items = match storage.vehicles_by(query, after.as_ref(), PAGE + 1)? {
        Ok(items) => items,
        Err(r) => return Ok(Response::Refused(r)),
    };
    let next = if items.len() > PAGE as usize {
        items.truncate(PAGE as usize);
        items.last().map(|v| format!("k1-{}-{binding}", v.id))
    } else {
        None
    };
    Ok(Response::Vehicles { items, next })
}
