// SPDX-License-Identifier: GPL-3.0-only
//! Container commands on the executor.
//!
//! The server checks the resource's grant, its stash filter and the input
//! before it submits any of these; the executor derives the actor, its bag,
//! its per-character stashes and its duty from the session's ready
//! character. Durable commands are one storage transaction each, answered
//! like any durable command.
//!
//! Drop expiry runs in executor order: [`ContainerCommand::Expire`] closes
//! due drops when the server's timer asks, and every command that reads or
//! moves a drop first closes that drop if it is due, so no command ever
//! sees a drop past its expiry. After a commit the job publishes, on its
//! ordered path and ahead of its result, the views it changed (the actor's
//! bag, a give's recipient: each online participant once) and then the
//! stashes and drops it changed (`inventory.container`).

use super::{At, Command, Response, Worker, answer, committed};
use crate::containers::ContainerEvent;
use crate::outcome::Fault;
use crate::projection::Fields;
use crate::storage::{Actor, Scope, Storage};
use fsx_domain::container_items::{GrantTo, TakeFrom};
use fsx_domain::containers::{ContainerRef, DropId, DropStack, GiveStack, TransferStack};
use fsx_domain::groups::GroupId;
use fsx_domain::stashes::{DefineStash, RemoveStash};
use fsx_types::{CharacterId, ErrorCode, OperationId, ResourceName};

/// Due drops one timer run closes at most; the next run continues.
pub const EXPIRE_BATCH: u32 = 32;

/// Container work for the executor.
#[derive(Clone, Debug)]
pub enum ContainerCommand {
    /// One page of a container the actor may open.
    List {
        at: At,
        container: ContainerRef,
        cursor: Option<String>,
    },
    Transfer {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: TransferStack,
    },
    Drop {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: DropStack,
    },
    Give {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: GiveStack,
    },
    /// Open drops in ID order: a resource-level read without an actor.
    Drops { cursor: Option<String> },
    /// Close due drops (the server's timer). No actor, no result value.
    Expire,
    /// A `List` or `Transfer` naming a stash the configuration does not
    /// define: a runtime stash is opened only by a resource in `access` (its
    /// own definer, or one listing `@<definer>`).
    Guarded {
        access: Vec<String>,
        command: Box<ContainerCommand>,
    },
    /// `stash.define`, resource-level, with the resource's `stash_limit`.
    DefineStash {
        resource: ResourceName,
        operation: OperationId,
        input: DefineStash,
        limit: u32,
    },
    /// `stash.remove`, resource-level.
    RemoveStash {
        resource: ResourceName,
        operation: OperationId,
        input: RemoveStash,
    },
    /// `inventory.listContainer`, resource-level.
    ListOwn {
        resource: ResourceName,
        container: ContainerRef,
        cursor: Option<String>,
    },
    /// `inventory.grantTo`, resource-level, with the resource's hourly
    /// budget for the item.
    GrantTo {
        resource: ResourceName,
        operation: OperationId,
        input: GrantTo,
        budget: u32,
    },
    /// `inventory.takeFrom`, resource-level.
    TakeFrom {
        resource: ResourceName,
        operation: OperationId,
        input: TakeFrom,
    },
}

impl ContainerCommand {
    pub fn mutates(&self) -> bool {
        matches!(
            self,
            ContainerCommand::Transfer { .. }
                | ContainerCommand::Drop { .. }
                | ContainerCommand::Give { .. }
                | ContainerCommand::Expire
                | ContainerCommand::DefineStash { .. }
                | ContainerCommand::RemoveStash { .. }
                | ContainerCommand::GrantTo { .. }
                | ContainerCommand::TakeFrom { .. }
        ) || matches!(self, ContainerCommand::Guarded { command, .. } if command.mutates())
    }

    /// A static name for the command's kind, for bounded diagnostics.
    pub fn label(&self) -> &'static str {
        match self {
            ContainerCommand::List { .. } => "inventory.container",
            ContainerCommand::Transfer { .. } => "inventory.transfer",
            ContainerCommand::Drop { .. } => "inventory.drop",
            ContainerCommand::Give { .. } => "inventory.give",
            ContainerCommand::Drops { .. } => "inventory.drops",
            ContainerCommand::Expire => "drops.expire",
            ContainerCommand::Guarded { command, .. } => command.label(),
            ContainerCommand::DefineStash { .. } => "stash.define",
            ContainerCommand::RemoveStash { .. } => "stash.remove",
            ContainerCommand::ListOwn { .. } => "inventory.listContainer",
            ContainerCommand::GrantTo { .. } => "inventory.grantTo",
            ContainerCommand::TakeFrom { .. } => "inventory.takeFrom",
        }
    }

    /// The stashes a command names, for the resource's stash filter.
    pub fn stashes(&self) -> Vec<&fsx_domain::containers::StashId> {
        let refs: Vec<&ContainerRef> = match self {
            ContainerCommand::List { container, .. } => vec![container],
            ContainerCommand::Transfer { input, .. } => vec![input.from(), input.to()],
            ContainerCommand::Guarded { command, .. } => return command.stashes(),
            _ => Vec::new(),
        };
        refs.into_iter()
            .filter_map(|r| match r {
                ContainerRef::Stash(s) => Some(s),
                _ => None,
            })
            .collect()
    }
}

impl From<ContainerCommand> for Command {
    fn from(c: ContainerCommand) -> Command {
        Command::Containers(Box::new(c))
    }
}

/// The drop a reference names, if any.
fn drop_of(r: &ContainerRef) -> Option<&DropId> {
    match r {
        ContainerRef::Drop(d) => Some(d),
        _ => None,
    }
}

impl<S: Storage> Worker<S> {
    pub(super) fn container_command(
        &mut self,
        command: ContainerCommand,
        now: i64,
    ) -> Result<Response, Fault> {
        match command {
            ContainerCommand::List {
                at,
                container,
                cursor,
            } => {
                let character = match self.ready(&at) {
                    Ok(c) => c,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                if let Some(d) = drop_of(&container) {
                    self.expire_due(now, Some(d))?;
                }
                let duty = self.duty_of(&character);
                crate::containers::list(
                    &mut self.storage,
                    &character,
                    &container,
                    duty.as_ref(),
                    cursor.as_deref(),
                    now,
                )
            }
            ContainerCommand::Transfer {
                at,
                resource,
                operation,
                input,
            } => {
                let character = match self.ready(&at) {
                    Ok(c) => c,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                for d in [input.from(), input.to()].into_iter().filter_map(drop_of) {
                    self.expire_due(now, Some(d))?;
                }
                let duty = self.duty_of(&character);
                let scope = scope(&character, resource, operation);
                let (a, changed) = self.storage.inventory_transfer(
                    &scope,
                    &self.era,
                    &input,
                    duty.as_ref(),
                    now,
                )?;
                self.after_commit(&at, &a, &[character], changed)?;
                Ok(answer(a))
            }
            ContainerCommand::Drop {
                at,
                resource,
                operation,
                input,
            } => {
                let character = match self.ready(&at) {
                    Ok(c) => c,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                let drop = DropId::from_bits(self.ids.drop_bits());
                let scope = scope(&character, resource, operation);
                let (a, changed) = self
                    .storage
                    .inventory_drop(&scope, &self.era, &input, &drop, now)?;
                self.after_commit(&at, &a, &[character], changed)?;
                Ok(answer(a))
            }
            ContainerCommand::Give {
                at,
                resource,
                operation,
                input,
            } => {
                let character = match self.ready(&at) {
                    Ok(c) => c,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                // Selected in a live session: loading, ready or repairing.
                let live = self.registry.views().get(&input.to).is_some();
                let scope = scope(&character, resource, operation);
                let a = self
                    .storage
                    .inventory_give(&scope, &self.era, &input, live, now)?;
                self.after_commit(&at, &a, &[character, input.to.clone()], Vec::new())?;
                Ok(answer(a))
            }
            ContainerCommand::Drops { cursor } => {
                self.expire_due(now, None)?;
                crate::containers::drops(&mut self.storage, cursor.as_deref(), now)
            }
            ContainerCommand::Expire => {
                let closed = self.expire_due(now, None)?;
                Ok(Response::Expired(closed))
            }
            ContainerCommand::Guarded { access, command } => {
                for stash in command.stashes() {
                    if let Some(owner) = self.storage.runtime_stash_owner(stash)?
                        && !access.contains(&owner)
                    {
                        return Ok(Response::Refused(crate::outcome::Refusal::new(
                            ErrorCode::Forbidden,
                            "the resource may not open this stash",
                        )));
                    }
                }
                self.container_command(*command, now)
            }
            ContainerCommand::DefineStash {
                resource,
                operation,
                input,
                limit,
            } => {
                let scope = super::session_checks::resource_scope(resource, operation);
                let a = self
                    .storage
                    .define_stash(&scope, &self.era, &input, limit, now)?;
                Ok(answer(a))
            }
            ContainerCommand::RemoveStash {
                resource,
                operation,
                input,
            } => {
                let scope = super::session_checks::resource_scope(resource, operation);
                let a = self.storage.remove_stash(&scope, &self.era, &input, now)?;
                Ok(answer(a))
            }
            ContainerCommand::ListOwn {
                resource,
                container,
                cursor,
            } => crate::containers::list_own(
                &mut self.storage,
                &resource,
                &container,
                cursor.as_deref(),
                now,
            ),
            ContainerCommand::GrantTo {
                resource,
                operation,
                input,
                budget,
            } => {
                let scope = super::session_checks::resource_scope(resource, operation);
                let (a, changed) = self
                    .storage
                    .grant_to_container(&scope, &self.era, &input, budget, now)?;
                self.publish_containers(changed);
                Ok(answer(a))
            }
            ContainerCommand::TakeFrom {
                resource,
                operation,
                input,
            } => {
                let scope = super::session_checks::resource_scope(resource, operation);
                let (a, changed) = self
                    .storage
                    .take_from_container(&scope, &self.era, &input, now)?;
                self.publish_containers(changed);
                Ok(answer(a))
            }
        }
    }

    /// The group the character is on duty for, from its live view.
    fn duty_of(&self, character: &CharacterId) -> Option<GroupId> {
        self.registry
            .roster()
            .view(character)
            .filter(|v| v.duty)
            .and_then(|v| v.state.job_group().cloned())
    }

    /// Close due drops (`only` that one) and publish them. Returns how many
    /// closed.
    fn expire_due(&mut self, now: i64, only: Option<&DropId>) -> Result<usize, Fault> {
        let closed = self
            .storage
            .expire_drops(&self.era, now, only, EXPIRE_BATCH)?;
        let n = closed.len();
        self.publish_containers(closed);
        Ok(n)
    }

    /// After a new commit: the changed views, then the changed containers,
    /// both ahead of the result. A stored receipt publishes nothing.
    fn after_commit(
        &mut self,
        at: &At,
        a: &crate::outcome::Answer,
        affected: &[CharacterId],
        changed: Vec<ContainerEvent>,
    ) -> Result<(), Fault> {
        if committed(a) {
            self.publish_after(at, affected, Fields::INVENTORY)?;
        }
        self.publish_containers(changed);
        Ok(())
    }

    /// Hand changed containers to the job's ordered path, if it has one.
    fn publish_containers(&mut self, changed: Vec<ContainerEvent>) {
        if changed.is_empty() {
            return;
        }
        if let Some(sink) = self.containers.as_mut() {
            // A refused hand-off means the link is gone; resources reread.
            let _ = sink(changed);
        }
    }
}

fn scope(character: &CharacterId, resource: ResourceName, operation: OperationId) -> Scope {
    Scope {
        actor: Actor::Character(character.clone()),
        resource,
        operation,
    }
}
