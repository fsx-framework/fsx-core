// SPDX-License-Identifier: GPL-3.0-only
//! Shop commands on the executor.
//!
//! The server checks the resource's grant and allowed offers before it
//! submits either command; the executor derives the buyer, payer and
//! destination from the session's ready character. `shop.offer` reads the
//! active terms and reserves nothing. `shop.purchase` is one storage
//! transaction answered like any durable command: a new terminal receipt, a
//! stored one for a retry, or a refusal before execution.
//!
//! Live views: a committed purchase changes the buyer's balance and bag.
//! The projection hook that publishes both belongs in [`Worker::purchase`],
//! after the storage call returns and before `answer`, exactly where a
//! committed `Command::Transfer` would publish the payer's balance.

use super::{At, Command, Response, Worker, answer, refused};
use crate::outcome::Fault;
use crate::projection::Fields;
use crate::storage::{Actor, Scope, Storage};
use fsx_domain::groups::GroupId;
use fsx_domain::shop::{OfferId, Purchase};
use fsx_types::{ErrorCode, OperationId, ResourceName};

/// Shop work for the executor.
#[derive(Clone, Debug)]
pub enum ShopCommand {
    /// The active terms of an allowed offer.
    Offer { at: At, offer: OfferId },
    /// Buy from an allowed offer for the session's ready character.
    Purchase {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: Purchase,
    },
}

impl ShopCommand {
    /// The offer a command names, for the resource's allowed-offer filter.
    pub fn offer(&self) -> &OfferId {
        match self {
            ShopCommand::Offer { offer, .. } => offer,
            ShopCommand::Purchase { input, .. } => &input.offer,
        }
    }

    pub fn mutates(&self) -> bool {
        matches!(self, ShopCommand::Purchase { .. })
    }

    /// A static name for the command's kind, for bounded diagnostics.
    pub fn label(&self) -> &'static str {
        match self {
            ShopCommand::Offer { .. } => "shop.offer",
            ShopCommand::Purchase { .. } => "shop.purchase",
        }
    }
}

impl From<ShopCommand> for Command {
    fn from(c: ShopCommand) -> Command {
        Command::Shop(c)
    }
}

impl<S: Storage> Worker<S> {
    pub(super) fn shop_command(
        &mut self,
        command: ShopCommand,
        now: i64,
    ) -> Result<Response, Fault> {
        match command {
            ShopCommand::Offer { at, offer } => {
                if let Err(r) = self.ready(&at) {
                    return Ok(Response::Refused(r));
                }
                Ok(match self.storage.shop_offer(&offer)? {
                    Ok(Some(terms)) => Response::Offer(terms),
                    Ok(None) => refused(ErrorCode::Forbidden, "the offer is not available"),
                    Err(r) => Response::Refused(r),
                })
            }
            ShopCommand::Purchase {
                at,
                resource,
                operation,
                input,
            } => self.purchase(&at, resource, operation, &input, now),
        }
    }

    fn purchase(
        &mut self,
        at: &At,
        resource: ResourceName,
        operation: OperationId,
        input: &Purchase,
        now: i64,
    ) -> Result<Response, Fault> {
        let buyer = match self.ready(at) {
            Ok(c) => c,
            Err(r) => return Ok(Response::Refused(r)),
        };
        // Duty is session-only: the live view says which group, if any.
        let duty: Option<GroupId> = self
            .registry
            .roster()
            .view(&buyer)
            .filter(|v| v.duty)
            .and_then(|v| v.state.job_group().cloned());
        let scope = Scope {
            actor: Actor::Character(buyer.clone()),
            resource,
            operation,
        };
        let a = self
            .storage
            .purchase(&scope, &self.era, input, duty.as_ref(), now)?;
        if super::committed(&a) {
            // The buyer's balance and bag summary change together at one
            // revision, published ahead of the result. The merchant has no
            // session. A retried receipt changes nothing, so it publishes
            // nothing.
            self.publish_after(at, &[buyer], Fields::MONEY | Fields::INVENTORY)?;
        }
        Ok(answer(a))
    }
}
