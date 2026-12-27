// SPDX-License-Identifier: GPL-3.0-only
//! Changes the adapter already answered (`[adapter] quick_calls`).
//!
//! A `decided` frame names the character instead of a session, because the
//! change must still be applied when the player has left or the link was
//! replaced meanwhile. The resource's grant and every filter of the same
//! `call` apply. The frames of a link run in the order they arrive, ahead
//! of gameplay calls sent after them, and are not refused by load: the
//! adapter took their place in the player's rate before it answered, and
//! the operation ID makes a repeated frame harmless.

use super::{End, Flight, Link};
use crate::calls::{call_command, invalid};
use crate::modules;
use crate::wire::Req;
use fsx_core::executor::{At, Command, ItemCommand, Lane};
use fsx_core::outcome::Refusal;
use fsx_protocol::{Object, Value};
use fsx_types::{CharacterId, ErrorCode, Generation, OperationId, ResourceName, SessionId};
use std::time::{Duration, Instant};

/// The remaining hourly budget of one item, asked for by the adapter.
const LEFT: &str = "inventory.left";
/// What the adapter may decide, and the grant each needs.
pub const METHODS: &[(&str, &str)] = &[
    ("money.pay", "money.pay"),
    ("money.charge", "money.charge"),
    ("money.move", "money.move"),
    ("inventory.grant", "inventory.grant"),
    ("inventory.takeItem", "inventory.take"),
    ("data.set", "data.write"),
];

/// A `decided` frame's own fields.
#[derive(Clone, Debug)]
pub struct Decided {
    pub resource: ResourceName,
    pub character: CharacterId,
    pub method: String,
    pub input: Object,
    pub operation: Option<OperationId>,
    /// Whose call it was, for the log only.
    pub session: Option<SessionId>,
}

/// The methods `resource` may have decided by the adapter: those it holds
/// the grant for. A resource with a pay budget has its payments decided by
/// the core, and so has a world with an issuance floor.
pub fn methods(
    cfg: &crate::config::Config,
    resource: &crate::config::Resource,
) -> Vec<&'static str> {
    let bounded = resource.budgets.pay.is_some()
        || cfg
            .economy
            .is_some_and(|e| e.clearing_floor != fsx_domain::economy::Floor::NONE);
    METHODS
        .iter()
        .filter(|(method, grant)| {
            let on = modules::capability(grant)
                .is_some_and(|c| cfg.modules.iter().any(|m| m == c.module));
            on && resource.grants.contains(*grant) && !(*method == "money.pay" && bounded)
        })
        .map(|(method, _)| *method)
        .collect()
}

/// The session a decided command names; the executor uses the character.
fn nobody() -> Result<At, Refusal> {
    Ok(At {
        session: SessionId::parse("decided").map_err(|_| invalid("session"))?,
        generation: Generation::ZERO,
    })
}

impl Link {
    pub(super) fn decided(&mut self, req: &Req, call: Decided) -> Result<(), End> {
        let command = match self.decided_command(&call) {
            Ok(c) => c,
            Err(e) => return self.reply_now(req, Err(e)),
        };
        if let Some(log) = self.audit.as_mut()
            && let Some(tag) = crate::audit::Tag::new(
                &call.method,
                call.resource.as_str(),
                call.session.as_ref().map(SessionId::as_str),
                &call.input,
            )
        {
            log.note(req.id.get(), tag);
        }
        let now = Instant::now();
        let charge = self
            .budget
            .admit_decided(&call.resource, call.session.as_ref(), now);
        let flight = Flight {
            resource: None,
            nonce: None,
            charge,
        };
        // Only the question about a budget can be late; see `is_settled`.
        let deadline = now + Duration::from_millis(u64::from(req.budget_ms));
        self.submit_by(
            req,
            command,
            Lane::Control,
            super::frames::fresh(),
            flight,
            deadline,
        )
    }

    fn decided_command(&self, call: &Decided) -> Result<Command, Refusal> {
        let cfg = &self.ctx.cfg;
        let forbidden = |message| Refusal::new(ErrorCode::Forbidden, message);
        if !cfg.adapter.ext.quick_calls {
            return Err(Refusal::new(
                ErrorCode::Unsupported,
                "adapter.quick_calls is off",
            ));
        }
        let policy = cfg
            .resources
            .get(call.resource.as_str())
            .ok_or_else(|| forbidden("the resource is not configured for this world"))?;
        let allowed = methods(cfg, policy);
        let method = call.method.as_str();
        let needed = if method == LEFT {
            "inventory.grant"
        } else {
            method
        };
        if !allowed.contains(&needed) {
            return Err(forbidden(
                "the adapter may not decide this method for the resource",
            ));
        }
        if method == LEFT {
            return self.left(call, policy);
        }
        let (at, resource, operation) = (nobody()?, call.resource.clone(), call.operation.clone());
        let command = if method == "data.set" {
            crate::identity_ext::command(
                method,
                at,
                resource,
                &call.input,
                operation,
                Some(&policy.grants),
            )?
        } else {
            call_command(method, at, resource, &call.input, operation)?
        };
        let command = crate::items::resolve(command, Some(policy), cfg)?;
        let command = crate::money_ext::budgeted(command, Some(policy));
        Ok(Command::Decided {
            character: call.character.clone(),
            command: Box::new(command),
        })
    }

    fn left(&self, call: &Decided, policy: &crate::config::Resource) -> Result<Command, Refusal> {
        let item = match call.input.get("itemId") {
            Some(Value::Str(s)) => fsx_domain::inventory::ItemId::parse(s).ok(),
            _ => None,
        }
        .ok_or_else(|| invalid("itemId must be an item ID"))?;
        let budget = policy.budgets.grant_items_per_hour.get(item.as_str());
        let budget = *budget.ok_or_else(|| {
            Refusal::new(
                ErrorCode::Forbidden,
                "the resource has no grant budget for this item",
            )
        })?;
        Ok(Command::Decided {
            character: call.character.clone(),
            command: Box::new(
                ItemCommand::Left {
                    at: nobody()?,
                    resource: call.resource.clone(),
                    item,
                    budget,
                }
                .into(),
            ),
        })
    }
}
