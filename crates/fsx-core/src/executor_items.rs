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
    /// What is left of the resource's hourly budgets.
    Left {
        at: At,
        resource: ResourceName,
        ask: Ask,
    },
}

/// Which hourly budgets [`ItemCommand::Left`] asks about, each with its
/// configured number.
#[derive(Clone, Debug)]
pub enum Ask {
    One(ItemId, u32),
    /// `more`: the resource has others after these.
    Page {
        budgets: Vec<(ItemId, u32)>,
        more: bool,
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
    fn items_left(
        &mut self,
        resource: &ResourceName,
        ask: &Ask,
        now: i64,
    ) -> Result<serde_json::Value, Fault> {
        let (budgets, more) = match ask {
            Ask::One(item, budget) => {
                let left = self.storage.items_left(resource, item, *budget, now)?;
                return Ok(serde_json::json!({ "left": left }));
            }
            Ask::Page { budgets, more } => (budgets, *more),
        };
        let spent = self.storage.items_spent(resource, now)?;
        let left: serde_json::Map<_, _> = budgets
            .iter()
            .map(|(item, budget)| {
                let used = spent.get(item.as_str()).copied().unwrap_or(0);
                let left = u64::from(*budget).saturating_sub(used);
                (item.as_str().to_owned(), left.into())
            })
            .collect();
        let mut value = serde_json::json!({ "left": left });
        if more && let Some((last, _)) = budgets.last() {
            value["next"] = last.as_str().into();
        }
        Ok(value)
    }

    pub(super) fn item_command(
        &mut self,
        command: ItemCommand,
        now: i64,
    ) -> Result<Response, Fault> {
        if let ItemCommand::Left { resource, ask, .. } = &command {
            return Ok(Response::Value(self.items_left(resource, ask, now)?));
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
