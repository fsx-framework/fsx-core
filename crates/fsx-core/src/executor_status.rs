// SPDX-License-Identifier: GPL-3.0-only
//! Item use and status on the executor.
//!
//! The server checks the resource's grant before it submits either command;
//! the executor derives the character from the session's ready view. Each
//! is one storage transaction answered like any durable command, and a
//! committed one publishes the actor's view once, ahead of its result: an
//! item use changes the bag and the statuses at one revision.
//!
//! Decay is never written by a timer. The selection hooks are here too: a
//! character's values resume decaying when it is selected and are stored,
//! with decay stopped, when its selection ends (its playtime accrues
//! between the same two moments), whether by logout, an abandoned or replaced
//! load, a dropped session or a stopping core. A startup after a crash
//! settles what was left selected (storage sync).

use super::{At, Command, Response, Worker, answer};
use crate::outcome::Fault;
use crate::projection::Fields;
use crate::storage::{Actor, Scope, Storage};
use fsx_domain::status::{AdjustStatus, UseItem};
use fsx_types::{CharacterId, OperationId, ResourceName};

/// Item use and status work for the executor.
#[derive(Clone, Debug)]
pub enum StatusCommand {
    /// `inventory.use` for the session's ready character.
    UseItem {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: UseItem,
    },
    /// `status.adjust` for the session's ready character.
    Adjust {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: AdjustStatus,
    },
}

impl StatusCommand {
    pub fn mutates(&self) -> bool {
        true
    }

    /// A static name for the command's kind, for bounded diagnostics.
    pub fn label(&self) -> &'static str {
        match self {
            StatusCommand::UseItem { .. } => "inventory.use",
            StatusCommand::Adjust { .. } => "status.adjust",
        }
    }
}

impl From<StatusCommand> for Command {
    fn from(c: StatusCommand) -> Command {
        Command::Status(c)
    }
}

impl<S: Storage> Worker<S> {
    pub(super) fn status_command(&mut self, command: StatusCommand) -> Result<Response, Fault> {
        let now_ms = self.clock.now_ms();
        let (at, resource, operation) = match &command {
            StatusCommand::UseItem {
                at,
                resource,
                operation,
                ..
            }
            | StatusCommand::Adjust {
                at,
                resource,
                operation,
                ..
            } => (at.clone(), resource.clone(), operation.clone()),
        };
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
            StatusCommand::UseItem { input, .. } => {
                self.storage.use_item(&scope, &self.era, input, now_ms)?
            }
            StatusCommand::Adjust { input, .. } => self
                .storage
                .adjust_status(&scope, &self.era, input, now_ms)?,
        };
        if super::committed(&a) {
            // One revision for the bag and the statuses together. A retried
            // receipt changes nothing, so it publishes nothing.
            let fields = match &command {
                StatusCommand::UseItem { .. } => Fields::INVENTORY | Fields::STATUS,
                StatusCommand::Adjust { .. } => Fields::STATUS,
            };
            self.publish_after(&at, &[character], fields)?;
        }
        Ok(answer(a))
    }

    /// Stop decay for every character whose selection ended since the last
    /// call and that has no view again: store its derived values. A fault
    /// stops the executor like any storage fault.
    pub(super) fn settle_released(&mut self) -> Result<(), Fault> {
        let released = self.registry.take_released();
        if released.is_empty() {
            return Ok(());
        }
        let now_ms = self.clock.now_ms();
        for (i, character) in released.iter().enumerate() {
            if released[..i].contains(character) || self.registry.views().get(character).is_some() {
                continue;
            }
            self.storage.status_release(character, now_ms)?;
            self.storage.playtime_release(character, now_ms)?;
        }
        Ok(())
    }

    /// Resume decay for a character being selected, before its view
    /// exists, and start its playtime.
    pub(super) fn select_status(&mut self, character: &CharacterId) -> Result<(), Fault> {
        let now_ms = self.clock.now_ms();
        self.storage.status_select(character, now_ms)?;
        self.storage.playtime_select(character, now_ms)
    }

    /// The executor is stopping with sessions still open: store every
    /// selected character's derived values, so the time the core is down
    /// never decays. Skipped after a fault: the connection is never used
    /// again, and the next startup settles them.
    pub(super) fn release_all(&mut self) -> Result<(), Fault> {
        let now_ms = self.clock.now_ms();
        let mut selected: Vec<CharacterId> = self.registry.views().characters().cloned().collect();
        selected.sort();
        for character in &selected {
            self.storage.status_release(character, now_ms)?;
            self.storage.playtime_release(character, now_ms)?;
        }
        Ok(())
    }
}
