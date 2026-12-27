// SPDX-License-Identifier: GPL-3.0-only
//! Resource issuance, removal and instance metadata on the executor:
//! `inventory.grant`, `inventory.take` and `inventory.setMetadata`.
//!
//! The server checks the resource's grant and, for a grant, finds its
//! hourly budget for the item before it submits; the executor derives the
//! actor from the session's ready character. The target is the actor's
//! own bag unless the input names another character. Each command is one
//! storage transaction answered like any durable command; a committed one
//! publishes the actor's and the target's views, ahead of its result.

use super::{Command, Response, Worker, answer, committed};
use crate::executor::At;
use crate::outcome::Fault;
use crate::projection::Fields;
use crate::storage::{Actor, Scope, Storage};
use fsx_domain::inventory::ItemId;
use fsx_domain::items::{GrantItems, SetMetadata, TakeItems};
use fsx_domain::items_ext::{SetBagLimit, TakeItem};
use fsx_types::{CharacterId, OperationId, ResourceName};

/// Item issuance and removal work for the executor.
#[derive(Clone, Debug)]
pub enum ItemCommand {
    /// `inventory.grant`, with the resource's hourly budget for the item.
    Grant {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: GrantItems,
        budget: u32,
    },
    Take {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: TakeItems,
    },
    SetMetadata {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: SetMetadata,
    },
    /// `inventory.takeItem`: one item across slots.
    TakeItem {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: TakeItem,
    },
    /// `inventory.setBagLimit`.
    SetBagLimit {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: SetBagLimit,
    },
    /// What is left of the resource's hourly `budget` for an item.
    Left {
        at: At,
        resource: ResourceName,
        item: ItemId,
        budget: u32,
    },
}

impl ItemCommand {
    pub fn mutates(&self) -> bool {
        !matches!(self, ItemCommand::Left { .. })
    }

    /// A static name for the command's kind, for bounded diagnostics.
    pub fn label(&self) -> &'static str {
        match self {
            ItemCommand::Grant { .. } => "inventory.grant",
            ItemCommand::Take { .. } => "inventory.take",
            ItemCommand::SetMetadata { .. } => "inventory.setMetadata",
            ItemCommand::TakeItem { .. } => "inventory.takeItem",
            ItemCommand::SetBagLimit { .. } => "inventory.setBagLimit",
            ItemCommand::Left { .. } => "inventory.left",
        }
    }

    fn parts(&self) -> Option<(&At, &ResourceName, &OperationId, Option<&CharacterId>)> {
        Some(match self {
            ItemCommand::Left { .. } => return None,
            ItemCommand::Grant {
                at,
                resource,
                operation,
                input,
                ..
            } => (at, resource, operation, input.character.as_ref()),
            ItemCommand::Take {
                at,
                resource,
                operation,
                input,
            } => (at, resource, operation, input.character.as_ref()),
            ItemCommand::SetMetadata {
                at,
                resource,
                operation,
                input,
            } => (at, resource, operation, input.character.as_ref()),
            ItemCommand::TakeItem {
                at,
                resource,
                operation,
                input,
            } => (at, resource, operation, input.character.as_ref()),
            ItemCommand::SetBagLimit {
                at,
                resource,
                operation,
                input,
            } => (at, resource, operation, input.character.as_ref()),
        })
    }
}

impl From<ItemCommand> for Command {
    fn from(c: ItemCommand) -> Command {
        Command::Items(Box::new(c))
    }
}

impl<S: Storage> Worker<S> {
    pub(super) fn item_command(
        &mut self,
        command: ItemCommand,
        now: i64,
    ) -> Result<Response, Fault> {
        if let ItemCommand::Left {
            resource,
            item,
            budget,
            ..
        } = &command
        {
            let left = self.storage.items_left(resource, item, *budget, now)?;
            return Ok(Response::Value(serde_json::json!({ "left": left })));
        }
        let Some((at, resource, operation, target)) = command.parts() else {
            return Err(Fault::Executor("an item command without parts".into()));
        };
        let (at, resource, operation) = (at.clone(), resource.clone(), operation.clone());
        let target = target.cloned();
        let character = match self.ready(&at) {
            Ok(c) => c,
            Err(r) => return Ok(Response::Refused(r)),
        };
        let scope = Scope {
            actor: Actor::Character(character.clone()),
            resource,
            operation,
        };
        let a = match &command {
            ItemCommand::Grant { input, budget, .. } => self
                .storage
                .grant_items(&scope, &self.era, input, *budget, now)?,
            ItemCommand::Take { input, .. } => {
                self.storage.take_items(&scope, &self.era, input, now)?
            }
            ItemCommand::SetMetadata { input, .. } => {
                self.storage.set_metadata(&scope, &self.era, input, now)?
            }
            ItemCommand::TakeItem { input, .. } => {
                self.storage.take_item(&scope, &self.era, input, now)?
            }
            ItemCommand::Left { .. } => {
                return Err(Fault::Executor("an item command without parts".into()));
            }
            ItemCommand::SetBagLimit { input, .. } => {
                self.storage.set_bag_limit(&scope, &self.era, input, now)?
            }
        };
        if committed(&a) {
            // The actor, then the target if another character is online.
            let target = target.unwrap_or_else(|| character.clone());
            self.publish_after(&at, &[character, target], Fields::INVENTORY)?;
        }
        Ok(answer(a))
    }
}
