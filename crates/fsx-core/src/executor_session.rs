// SPDX-License-Identifier: GPL-3.0-only
//! Session state checks on the executor: which commands a session may run
//! in its current state, and the receipt scope it acts under.

use super::{At, Worker};
use crate::outcome::Refusal;
use crate::registry::SessionState;
use crate::storage::{Actor, Scope, Storage};
use fsx_types::{AccountId, CharacterId, ErrorCode, OperationId, ResourceName};

impl<S: Storage> Worker<S> {
    /// The character of a ready session: money, inventory and other gameplay
    /// commands act only for a selected, activated character.
    pub(super) fn ready(&self, at: &At) -> Result<CharacterId, Refusal> {
        let s = self.registry.current(&at.session, at.generation)?;
        match &s.state {
            SessionState::Ready { character } => Ok(character.clone()),
            SessionState::Repairing { .. } => Err(repairing()),
            _ => Err(Refusal::new(
                ErrorCode::NotReady,
                "only for a selected, ready character",
            )),
        }
    }

    /// The account behind a current session that is choosing a character.
    pub(super) fn selecting(&self, at: &At) -> Result<AccountId, Refusal> {
        let s = self.registry.current(&at.session, at.generation)?;
        match s.state {
            SessionState::Selecting => Ok(s.account.clone()),
            _ => Err(Refusal::new(
                ErrorCode::NotReady,
                "only while choosing a character; log out first",
            )),
        }
    }

    /// The account behind a session that may choose a character: selecting,
    /// or loading a choice it may replace.
    pub(super) fn selectable(&self, at: &At) -> Result<AccountId, Refusal> {
        let s = self.registry.current(&at.session, at.generation)?;
        match s.state {
            SessionState::Selecting | SessionState::Loading { .. } => Ok(s.account.clone()),
            SessionState::Ready { .. } | SessionState::Repairing { .. } => Err(Refusal::new(
                ErrorCode::NotReady,
                "a character is already selected; log out first",
            )),
        }
    }

    /// The stable actor of a session: the account while selecting, the
    /// character once ready. A view under repair keeps its actor, so
    /// receipts stay readable and settleable (as in the adapter).
    pub(super) fn actor(&self, at: &At) -> Result<Actor, Refusal> {
        let s = self.registry.current(&at.session, at.generation)?;
        match &s.state {
            SessionState::Selecting => Ok(Actor::Account(s.account.clone())),
            SessionState::Ready { character } | SessionState::Repairing { character } => {
                Ok(Actor::Character(character.clone()))
            }
            SessionState::Loading { .. } => Err(Refusal::new(
                ErrorCode::NotReady,
                "the character is still loading",
            )),
        }
    }

    /// The receipt scope for a session, or for the resource itself when a
    /// receipt lookup has no session (a resource-level write's).
    pub(super) fn scope_of(
        &self,
        at: Option<&At>,
        resource: ResourceName,
        operation: OperationId,
    ) -> Result<Scope, Refusal> {
        match at {
            Some(at) => self.scope(at, resource, operation),
            None => Ok(resource_scope(resource, operation)),
        }
    }

    /// The receipt scope for a session: the account while selecting, the
    /// character once ready. The core derives the actor; a request can
    /// never name it.
    pub(super) fn scope(
        &self,
        at: &At,
        resource: ResourceName,
        operation: OperationId,
    ) -> Result<Scope, Refusal> {
        Ok(Scope {
            actor: self.actor(at)?,
            resource,
            operation,
        })
    }
}

/// The receipt scope of a resource-level write: the resource's reserved
/// actor (`storage::ResourceActor`).
pub(super) fn resource_scope(resource: ResourceName, operation: OperationId) -> Scope {
    Scope {
        actor: Actor::Resource(crate::storage::ResourceActor::of(&resource)),
        resource,
        operation,
    }
}

/// Gameplay and reads for a view under repair.
pub(super) fn repairing() -> Refusal {
    Refusal::new(ErrorCode::NotReady, "the view is being repaired")
}
