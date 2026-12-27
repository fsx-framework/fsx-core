// SPDX-License-Identifier: GPL-3.0-only
//! Vehicles on the executor.
//!
//! The server checks the resource's grant, its registration budget for the
//! model and the input before it submits; the executor derives the actor
//! from the session's ready character. `vehicle.get` is a resource-level
//! read without an actor. Each durable command is one storage transaction
//! answered like any durable command; a new commit hands its
//! `vehicle.changed` event to the job's ordered path, ahead of its result.

use super::{Command, Response, Worker, answer};
use crate::executor::At;
use crate::outcome::Fault;
use crate::storage::{Actor, Scope, Storage, VehicleChange};
use crate::vehicles::{VehicleEvent, VehicleLookup, VehicleQuery};
use fsx_domain::vehicles::RegisterVehicle;
use fsx_domain::vehicles_ext::{RegisterAny, RegisterBudget};
use fsx_types::{OperationId, ResourceName};

/// Vehicle work for the executor.
#[derive(Clone, Debug)]
pub enum VehicleCommand {
    /// The actor's owned and keyed vehicles.
    List { at: At, cursor: Option<String> },
    /// One vehicle by ID or plate: a resource-level read.
    Get { by: VehicleLookup },
    /// `vehicle.register`, with the resource's hourly budget.
    Register {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: RegisterVehicle,
        budget: RegisterBudget,
    },
    /// `vehicle.registerAny`, resource-level.
    RegisterAny {
        resource: ResourceName,
        operation: OperationId,
        input: RegisterAny,
        budget: RegisterBudget,
    },
    /// `setStored`, `setProps`, `transfer` or `setKeys`. `store_any` is the
    /// resource's `vehicle.store_any` grant.
    Change {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        change: VehicleChange,
        store_any: bool,
    },
    /// A resource-level change without an actor:
    /// `vehicle.setStored` under `vehicle.store_any`, `vehicle.setPlate`
    /// and `vehicle.deregister`; and `vehicle.setProps` under
    /// `vehicle.update_any` and `vehicle.transferAny`.
    ChangeAny {
        resource: ResourceName,
        operation: OperationId,
        change: VehicleChange,
        store_any: bool,
    },
    /// `vehicles.listByOwner` and `vehicles.listOut`: resource-level reads.
    ListBy {
        query: VehicleQuery,
        cursor: Option<String>,
    },
}

impl VehicleCommand {
    pub fn mutates(&self) -> bool {
        matches!(
            self,
            VehicleCommand::Register { .. }
                | VehicleCommand::RegisterAny { .. }
                | VehicleCommand::Change { .. }
                | VehicleCommand::ChangeAny { .. }
        )
    }

    /// A static name for the command's kind, for bounded diagnostics.
    pub fn label(&self) -> &'static str {
        match self {
            VehicleCommand::List { .. } => "vehicle.list",
            VehicleCommand::Get { .. } => "vehicle.get",
            VehicleCommand::Register { .. } => "vehicle.register",
            VehicleCommand::RegisterAny { .. } => "vehicle.registerAny",
            VehicleCommand::Change { .. } => "vehicle.change",
            VehicleCommand::ChangeAny { .. } => "vehicle.changeAny",
            VehicleCommand::ListBy { .. } => "vehicles.list",
        }
    }
}

impl From<VehicleCommand> for Command {
    fn from(c: VehicleCommand) -> Command {
        Command::Vehicles(Box::new(c))
    }
}

impl<S: Storage> Worker<S> {
    pub(super) fn vehicle_command(
        &mut self,
        command: VehicleCommand,
        now: i64,
    ) -> Result<Response, Fault> {
        match command {
            VehicleCommand::List { at, cursor } => match self.ready(&at) {
                Ok(character) => {
                    crate::vehicles::list(&mut self.storage, &character, cursor.as_deref())
                }
                Err(r) => Ok(Response::Refused(r)),
            },
            VehicleCommand::Get { by } => Ok(match self.storage.vehicle(&by)? {
                Ok(Some(v)) => Response::Vehicle(Box::new(v)),
                Ok(None) => Response::Refused(crate::outcome::Refusal::new(
                    fsx_types::ErrorCode::InvalidArgument,
                    "no such vehicle",
                )),
                Err(r) => Response::Refused(r),
            }),
            VehicleCommand::Register {
                at,
                resource,
                operation,
                input,
                budget,
            } => {
                let character = match self.ready(&at) {
                    Ok(c) => c,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                let scope = Scope {
                    actor: Actor::Character(character),
                    resource,
                    operation,
                };
                let (a, events) = self
                    .storage
                    .register_vehicle(&scope, &self.era, &input, budget, now)?;
                self.publish_vehicles(events);
                Ok(answer(a))
            }
            VehicleCommand::RegisterAny {
                resource,
                operation,
                input,
                budget,
            } => {
                let scope = super::session_checks::resource_scope(resource, operation);
                let (a, events) = self
                    .storage
                    .register_vehicle_any(&scope, &self.era, &input, budget, now)?;
                self.publish_vehicles(events);
                Ok(answer(a))
            }
            VehicleCommand::Change {
                at,
                resource,
                operation,
                change,
                store_any,
            } => {
                let character = match self.ready(&at) {
                    Ok(c) => c,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                let scope = Scope {
                    actor: Actor::Character(character),
                    resource,
                    operation,
                };
                let (a, events) = self
                    .storage
                    .change_vehicle(&scope, &self.era, &change, store_any, now)?;
                self.publish_vehicles(events);
                Ok(answer(a))
            }
            VehicleCommand::ChangeAny {
                resource,
                operation,
                change,
                store_any,
            } => {
                let scope = super::session_checks::resource_scope(resource, operation);
                let (a, events) = self
                    .storage
                    .change_vehicle(&scope, &self.era, &change, store_any, now)?;
                self.publish_vehicles(events);
                Ok(answer(a))
            }
            VehicleCommand::ListBy { query, cursor } => {
                crate::vehicles::list_by(&mut self.storage, &query, cursor.as_deref())
            }
        }
    }

    /// Hand changed vehicles to the job's ordered path, if it has one.
    fn publish_vehicles(&mut self, changed: Vec<VehicleEvent>) {
        if changed.is_empty() {
            return;
        }
        if let Some(sink) = self.vehicles.as_mut() {
            // A refused hand-off means the link is gone; resources reread.
            let _ = sink(changed);
        }
    }
}
