// SPDX-License-Identifier: GPL-3.0-only
//! `inventory.grantTo`, `inventory.takeFrom` and `inventory.listContainer`
//! at the server boundary: their exact inputs, the grant
//! budget shared with `inventory.grant`, and the `vehicle.read` grant a
//! vehicle's container needs. Storage checks that a stash is the
//! resource's own.

use crate::config::{Config, Resource};
use crate::containers::{container, cursor};
use crate::items::{fields, grant_budget, invalid, item, metadata, quantity, reason, slot};
use fsx_core::executor::{Command, ContainerCommand};
use fsx_core::outcome::Refusal;
use fsx_domain::container_items::{GrantTo, TakeFrom, resource_container};
use fsx_domain::containers::ContainerRef;
use fsx_domain::items::GrantItems;
use fsx_domain::items_ext::TakeItem;
use fsx_protocol::Object;
use fsx_types::{ErrorCode, OperationId, ResourceName};

/// The resource's container: a stash or a vehicle part.
fn target(input: &Object) -> Result<ContainerRef, Refusal> {
    container(input.get("container")).and_then(|c| {
        if resource_container(&c) {
            Ok(c)
        } else {
            Err(invalid(
                "container is {kind: stash, id} or {kind: vehicle, id, part}",
            ))
        }
    })
}

/// The executor command, with its input validated. A grant's budget is
/// filled in by [`resolve`].
pub(crate) fn command(
    method: &str,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    let operation = operation.ok_or_else(|| invalid("operationId is required"));
    Ok(match method {
        "inventory.listContainer" => {
            fields(input, &["container", "cursor"], &["container"])?;
            ContainerCommand::ListOwn {
                resource,
                container: target(input)?,
                cursor: cursor(input)?,
            }
        }
        "inventory.grantTo" => {
            fields(
                input,
                &["container", "itemId", "quantity", "metadata", "reason"],
                &["container", "itemId", "quantity", "reason"],
            )?;
            ContainerCommand::GrantTo {
                input: GrantTo {
                    container: target(input)?,
                    items: GrantItems {
                        character: None,
                        item: item(input)?,
                        quantity: quantity(input)?,
                        metadata: input.get("metadata").map(metadata).transpose()?,
                        reason: reason(input)?,
                    },
                },
                resource,
                operation: operation?,
                budget: 0,
            }
        }
        "inventory.takeFrom" => {
            fields(
                input,
                &[
                    "container",
                    "itemId",
                    "quantity",
                    "slot",
                    "metadata",
                    "reason",
                ],
                &["container", "itemId", "quantity", "reason"],
            )?;
            ContainerCommand::TakeFrom {
                input: TakeFrom {
                    container: target(input)?,
                    items: TakeItem {
                        character: None,
                        item: item(input)?,
                        quantity: quantity(input)?,
                        metadata: input.get("metadata").map(metadata).transpose()?,
                        reason: reason(input)?,
                    },
                    slot: input.get("slot").map(|_| slot(input)).transpose()?,
                },
                resource,
                operation: operation?,
            }
        }
        _ => return Err(Refusal::new(ErrorCode::Unsupported, "unknown method")),
    }
    .into())
}

/// Refuse a vehicle's container without the `vehicle.read` grant, and fill
/// a grant's budget. Other commands pass unchanged.
pub(crate) fn resolve(
    command: Command,
    resource: Option<&Resource>,
    cfg: &Config,
) -> Result<Command, Refusal> {
    let Command::Containers(mut c) = command else {
        return Ok(command);
    };
    let container = match &*c {
        ContainerCommand::ListOwn { container, .. } => container,
        ContainerCommand::GrantTo { input, .. } => &input.container,
        ContainerCommand::TakeFrom { input, .. } => &input.container,
        _ => return Ok(Command::Containers(c)),
    };
    if matches!(container, ContainerRef::Vehicle(..))
        && !resource.is_some_and(|r| r.grants.contains("vehicle.read"))
    {
        return Err(Refusal::new(
            ErrorCode::Forbidden,
            "a vehicle's container needs the vehicle.read grant",
        ));
    }
    if let ContainerCommand::GrantTo { input, budget, .. } = &mut *c {
        *budget = grant_budget(&input.items, resource, cfg)?;
    }
    Ok(Command::Containers(c))
}
