// SPDX-License-Identifier: GPL-3.0-only
//! Inbound requests on the link: registration and
//! retirement, binding and closing, selection acknowledgments, repairs and
//! calls. Each request is admitted with its worst-case output reserved
//! (`link_admit.rs`) before any work is queued. Retire and close are fences:
//! they are answered at once and never refused, not even while draining.

use super::admit::{Full, SMALL_FRAME};
use super::rate::Class;
use super::wait::Call;
use super::{End, Flight, Instance, Link, MAX_LINK_NONCES, changes};
use crate::calls::{allowed, call_command, call_rule, invalid, resource_command};
use crate::methods::{EITHER_METHODS, RESOURCE_METHODS};
use crate::modules;
use crate::wire::{Inbound, Req};
use fsx_core::executor::{At, Command, Lane, MoneyCommand, VehicleCommand};
use fsx_core::outcome::Refusal;
use fsx_domain::identity::Identifier;
use fsx_types::{ErrorCode, ResourceName};
use serde_json::json;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The worst-case output of a call: its result (a full frame for lists),
/// any change batch, and a selection's snapshot.
pub(super) fn call_output(command: &Command, max_frame: usize) -> usize {
    let result = match command {
        Command::ListCharacters { .. }
        | Command::RecentOperations { .. }
        | Command::ListInventory { .. }
        | Command::ListGroups { .. } => max_frame + 4,
        // The page reads, a guarded one included.
        Command::Containers(c) if !c.mutates() => max_frame + 4,
        Command::Identity(c)
            if matches!(
                **c,
                fsx_core::executor::IdentityCommand::DataGet { .. }
                    | fsx_core::executor::IdentityCommand::Bans { .. }
                    | fsx_core::executor::IdentityCommand::SharedGet { .. }
                    | fsx_core::executor::IdentityCommand::SharedList { .. }
            ) =>
        {
            max_frame + 4
        }
        Command::GroupMembers { .. } => max_frame + 4,
        // A page of account data, as a page of character data.
        Command::Admin(c) if matches!(**c, fsx_core::executor::AdminCommand::DataGet { .. }) => {
            max_frame + 4
        }
        // A vehicle carries up to 4 KiB of props.
        Command::Vehicles(c)
            if matches!(
                **c,
                VehicleCommand::List { .. } | VehicleCommand::Get { .. }
            ) =>
        {
            max_frame + 4
        }
        Command::Money(c)
            if matches!(
                **c,
                MoneyCommand::History { .. } | MoneyCommand::Invoices { .. }
            ) =>
        {
            max_frame + 4
        }
        _ => SMALL_FRAME,
    };
    let batch = match command {
        Command::ReadFresh { .. } | Command::SetDuty { .. } => SMALL_FRAME,
        c if c.mutates() => SMALL_FRAME,
        _ => 0,
    };
    let snapshot = match command {
        Command::SelectCharacter { .. } => SMALL_FRAME,
        _ => 0,
    };
    // Changed stashes and drops, and drops a lazy expiry closes first: one
    // `containers` frame, bounded like a batch (`frame_floor.rs`).
    let containers = match command {
        Command::Containers(_) => SMALL_FRAME,
        // Its `vehicle.changed` event: one `vehicles` frame.
        Command::Vehicles(c) if c.mutates() => SMALL_FRAME,
        _ => 0,
    };
    let data = match command {
        Command::Identity(c)
            if matches!(
                **c,
                fsx_core::executor::IdentityCommand::DataSet { .. }
                    | fsx_core::executor::IdentityCommand::SharedSet { .. }
            ) =>
        {
            SMALL_FRAME
        }
        _ => 0,
    };
    // A creation, deletion or licence change: one `identity` frame.
    let identity = match command {
        Command::CreateCharacter { .. } => SMALL_FRAME,
        Command::Identity(c)
            if matches!(
                **c,
                fsx_core::executor::IdentityCommand::CreateProfiled { .. }
                    | fsx_core::executor::IdentityCommand::Delete { .. }
            ) =>
        {
            SMALL_FRAME
        }
        Command::Admin(c) if c.mutates() => SMALL_FRAME,
        _ => 0,
    };
    // An invoice's `invoice.changed`: one `money` frame; and each job that
    // may post money its `money.changed` frame.
    let money = match command {
        Command::Money(c)
            if matches!(
                **c,
                MoneyCommand::Call { .. } | MoneyCommand::ResourceCall { .. }
            ) =>
        {
            SMALL_FRAME
        }
        _ => 0,
    } + if command.moves_money() {
        SMALL_FRAME
    } else {
        0
    };
    result + batch + snapshot + containers + data + money + identity
}

impl Link {
    pub(super) fn handle(&mut self, frame: Inbound, size: usize) -> Result<(), End> {
        let req = match &frame {
            Inbound::Ping { nonce } => return self.send(self.out.pong(nonce)),
            Inbound::Pong => return Ok(()),
            Inbound::Register { req, .. }
            | Inbound::Retire { req, .. }
            | Inbound::Bind { req, .. }
            | Inbound::Close { req, .. }
            | Inbound::Installed { req, .. }
            | Inbound::Repair { req, .. }
            | Inbound::Call { req, .. }
            | Inbound::Decided { req, .. } => req.clone(),
        };
        // Request IDs strictly increase on a link and are never reused.
        if req.id.get() <= self.last_request {
            return Err(End::Violation("request ID did not increase".into()));
        }
        self.last_request = req.id.get();
        // Fences are never refused: a drain still applies them.
        let fence = matches!(frame, Inbound::Close { .. } | Inbound::Retire { .. });
        if self.draining && !fence {
            self.budget.refused_draining();
            return self.reject(
                &req,
                Refusal::new(ErrorCode::Unavailable, "core is draining"),
                None,
            );
        }
        match frame {
            Inbound::Ping { .. } | Inbound::Pong => Ok(()),
            Inbound::Register {
                resource,
                instance,
                required,
                ..
            } => self.register(&req, resource, instance, &required),
            Inbound::Retire {
                resource, instance, ..
            } => {
                if self
                    .instances
                    .get(&resource)
                    .is_some_and(|i| i.id == instance)
                    && let Some(old) = self.instances.remove(&resource)
                {
                    // Queued work of the instance unwinds unexecuted.
                    old.cancelled.store(true, Ordering::Release);
                    for sync in self.pending_where(|p| p.owner.as_ref() == Some(&resource)) {
                        let refusal =
                            Refusal::new(ErrorCode::Unavailable, "resource instance retired");
                        self.abandon(&sync, refusal, true);
                    }
                }
                self.reply_now(&req, Ok(json!({})))
            }
            Inbound::Close { nonce, .. } => {
                // The executor's fence lane never refuses for load. Forget
                // the nonce only once the close is queued; otherwise
                // teardown retries it.
                let r = self.ctx.exec.close(nonce.clone()).map(|()| json!({}));
                if r.is_ok() {
                    self.nonces.remove(&nonce);
                }
                self.reply_now(&req, r)
            }
            Inbound::Bind {
                source,
                nonce,
                provider,
                identifier,
                tokens,
                ..
            } => {
                let identifier = match Identifier::license(&provider, &identifier) {
                    Ok(i) => i,
                    Err(_) => {
                        return self
                            .reply_now(&req, Err(invalid("provider or identifier is not valid")));
                    }
                };
                if self.nonces.len() >= MAX_LINK_NONCES {
                    return self.reject(
                        &req,
                        Refusal::new(ErrorCode::Overloaded, "too many bindings on this link"),
                        None,
                    );
                }
                let charge = match self.budget.admit_control(size, SMALL_FRAME, self.queued()) {
                    Ok(c) => c,
                    Err(r) => return self.reject(&req, r, None),
                };
                self.nonces.insert(nonce.clone());
                let command = Command::Bind {
                    nonce: nonce.clone(),
                    source,
                    identifier,
                    tokens,
                };
                let flight = Flight {
                    resource: None,
                    nonce: Some(nonce),
                    charge,
                };
                self.submit(&req, command, Lane::Control, fresh(), flight)
            }
            Inbound::Installed {
                session,
                generation,
                sync,
                rev,
                ..
            } if changes::is_repair(&sync) => {
                self.repair_installed(&req, size, session, generation, &sync, rev.get())
            }
            Inbound::Installed {
                session,
                generation,
                sync,
                rev,
                ..
            } => self.installed(&req, size, session, generation, sync, rev.get()),
            Inbound::Repair {
                session,
                generation,
                sync,
                ..
            } => self.repair(&req, size, session, generation, sync),
            Inbound::Decided { call, .. } => self.decided(&req, call),
            Inbound::Call {
                resource,
                instance,
                session,
                method,
                input,
                operation,
                ..
            } => self.call(
                &req, size, resource, instance, session, method, input, operation,
            ),
        }
    }

    /// A `call`: registration, method, module and grant checks, the
    /// session shape, input and filters, then admission and the executor.
    #[allow(clippy::too_many_arguments)]
    fn call(
        &mut self,
        req: &Req,
        size: usize,
        resource: ResourceName,
        instance: fsx_types::InstanceId,
        session: Option<(fsx_types::SessionId, fsx_types::Generation)>,
        method: String,
        input: fsx_protocol::Object,
        operation: Option<fsx_types::OperationId>,
    ) -> Result<(), End> {
        let req = req.clone();
        let Some(inst) = self.instances.get(&resource).filter(|i| i.id == instance) else {
            return self.reply_now(
                &req,
                Err(Refusal::new(
                    ErrorCode::NotReady,
                    "resource instance is not registered",
                )),
            );
        };
        let Some((capability, durable)) = call_rule(&method, &input) else {
            return self.reply_now(
                &req,
                Err(Refusal::new(ErrorCode::Unsupported, "unknown method")),
            );
        };
        // A disabled provider's calls are unsupported.
        let provider = modules::capability(capability).map(|c| c.module);
        if provider.is_some_and(|m| !self.ctx.cfg.modules.iter().any(|e| e == m)) {
            return self.reply_now(
                &req,
                Err(Refusal::new(
                    ErrorCode::Unsupported,
                    "the module for this method is not enabled",
                )),
            );
        }
        if !inst.grants.contains(capability) {
            return self.reply_now(
                &req,
                Err(Refusal::new(
                    ErrorCode::Forbidden,
                    "the resource lacks the grant for this method",
                )),
            );
        }
        if !durable && operation.is_some() {
            return self.reply_now(
                &req,
                Err(invalid("operationId is not accepted for this method")),
            );
        }
        let cancelled = inst.cancelled.clone();
        // Resource-level calls have no actor; every other call names one,
        // and a receipt lookup may do either.
        let either = EITHER_METHODS.contains(&method.as_str());
        let resource_level = RESOURCE_METHODS.contains(&method.as_str());
        let at = match (session, resource_level, either) {
            (Some((session, generation)), false, _) => Some(At {
                session,
                generation,
            }),
            (None, true, _) | (None, false, true) => None,
            (Some(_), true, _) => {
                return self.reply_now(
                    &req,
                    Err(invalid("this method takes no sessionId or generation")),
                );
            }
            (None, false, false) => {
                return self.reply_now(
                    &req,
                    Err(invalid("this method needs sessionId and generation")),
                );
            }
        };
        let rate_at = Instant::now();
        if method == "inventory.catalog" || method == "groups.catalog" {
            // From the configuration, fixed for the process: no executor.
            let value = if method == "groups.catalog" {
                crate::groups_ext::catalog(&self.ctx.cfg, &input)
            } else {
                crate::containers::catalog(&self.ctx.cfg, &input)
            };
            if let Err(e) = &value
                && e.code == ErrorCode::InvalidArgument
            {
                return self.reply_now(&req, value);
            }
            let charge = match self.budget.admit_resource(
                &resource,
                size,
                self.max_frame + 4,
                self.queued(),
                Some((Class::Read, rate_at)),
            ) {
                Ok(c) => c,
                Err(r) => {
                    let after = self.budget.take_retry_after();
                    return self.reject_after(&req, r, Some(&resource), after);
                }
            };
            self.flights.insert(
                req.id.get(),
                Flight {
                    resource: Some(resource),
                    nonce: None,
                    charge,
                },
            );
            return self.finish(&req.id, value);
        }
        // Group management, offers and stashes need the explicit filters too.
        let policy = self.ctx.cfg.resources.get(resource.as_str());
        let built = match &at {
            Some(at) if matches!(method.as_str(), "data.get" | "data.set") => {
                crate::identity_ext::command(
                    &method,
                    at.clone(),
                    resource.clone(),
                    &input,
                    operation,
                    policy.map(|p| &p.grants),
                )
            }
            Some(at) => call_command(&method, at.clone(), resource.clone(), &input, operation),
            None => resource_command(&method, resource.clone(), &input, operation),
        };
        let command = match built
            .and_then(|c| allowed(&c, policy).map(|()| c))
            .and_then(|c| crate::containers::allowed(&c, policy, &self.ctx.cfg).map(|()| c))
            .and_then(|c| crate::identity_ext::allowed_for(&c, &resource, policy).map(|()| c))
            .and_then(|c| crate::world_data::allowed(&c, &resource, policy).map(|()| c))
            .and_then(|c| crate::items::resolve(c, policy, &self.ctx.cfg))
            .and_then(|c| crate::container_items::resolve(c, policy, &self.ctx.cfg))
            .and_then(|c| crate::vehicles::resolve(c, policy, &self.ctx.cfg))
            .and_then(|c| crate::stashes_ext::guard(c, &resource, policy, &self.ctx.cfg))
            .map(|c| crate::money_ext::budgeted(c, policy))
            .and_then(|c| crate::identity_admin::resolve(c, &resource, policy, &self.ctx.cfg))
        {
            Ok(command) => command,
            Err(e) => return self.reply_now(&req, Err(e)),
        };
        // A call with a log category is summarized after it commits.
        let audit = self.audit.as_ref().and_then(|_| {
            crate::audit::Tag::new(
                &method,
                resource.as_str(),
                at.as_ref().map(|a| a.session.as_str()),
                &input,
            )
        });
        let budget = u64::from(req.budget_ms).min(self.ctx.cfg.limits.call_ms);
        let call = Call {
            size,
            output: call_output(&command, self.max_frame),
            resource,
            at,
            logout: method == "character.logout",
            command,
            cancelled,
            audit,
            deadline: Instant::now() + Duration::from_millis(budget),
            paid: false,
            req,
        };
        match self.full(&call) {
            // Behind an earlier call of its lane, or nothing free: wait for
            // a place, if the line has one.
            full if full.is_some() || self.waiting.behind(&call) => {
                // With nothing in flight, no place would ever free.
                let waits = self.in_flight() > 0
                    && full != Some(Full::RequestBytes)
                    && self.budget.request_room(self.waiting.bytes() + call.size)
                    && self.waiting.has_room(&call);
                if waits {
                    let session = call.at.as_ref().map(|a| &a.session);
                    if let Some(class) = Class::of(&call.command)
                        && let Err(r) =
                            self.budget
                                .pay_rate(&call.resource, session, class, Instant::now())
                    {
                        let after = self.budget.take_retry_after();
                        return self.reject_after(&call.req, r, Some(&call.resource), after);
                    }
                    self.waiting.push(Call { paid: true, ..call });
                    return Ok(());
                }
                let refusal = self.budget.refuse(full.unwrap_or(Full::Actor));
                self.reject(&call.req, refusal, Some(&call.resource))
            }
            _ => self.start(call),
        }
    }

    fn full(&self, call: &Call) -> Option<Full> {
        self.budget.full(
            &call.resource,
            call.at.as_ref().map(|a| &a.session),
            call.size,
            call.output,
            self.queued(),
        )
    }

    /// Start the waiting calls that now fit, and answer those cancelled or
    /// out of time.
    pub(super) fn start_waiting(&mut self) -> Result<(), End> {
        if self.waiting.is_empty() {
            return Ok(());
        }
        for call in self.waiting.take_dead(Instant::now()) {
            let refusal = if call.cancelled.load(Ordering::Acquire) {
                Refusal::new(ErrorCode::Unavailable, "resource instance retired")
            } else {
                Refusal::new(
                    ErrorCode::DeadlineExceeded,
                    "deadline passed while waiting for capacity",
                )
            };
            self.reject(&call.req, refusal, Some(&call.resource))?;
        }
        loop {
            let mut waiting = std::mem::take(&mut self.waiting);
            let next = waiting.next(|c| match self.full(c) {
                None => Some(true),
                Some(Full::InFlight) => None,
                Some(_) => Some(false),
            });
            self.waiting = waiting;
            match next {
                Some(call) => self.start(call)?,
                None => return Ok(()),
            }
        }
    }

    /// Answer every waiting call unexecuted: the link is draining.
    pub(super) fn refuse_waiting(&mut self) -> Result<(), End> {
        for call in self.waiting.take_all() {
            self.budget.refused_draining();
            let refusal = Refusal::new(ErrorCode::Unavailable, "core is draining");
            self.reject(&call.req, refusal, Some(&call.resource))?;
        }
        Ok(())
    }

    /// Admit a checked call and queue it on the executor.
    fn start(&mut self, call: Call) -> Result<(), End> {
        let rate = Class::of(&call.command)
            .filter(|_| !call.paid)
            .map(|c| (c, Instant::now()));
        let queued = self.queued();
        let admitted = match &call.at {
            Some(at) => self.budget.admit_business(
                &call.resource,
                &at.session,
                call.size,
                call.output,
                queued,
                rate,
            ),
            None => {
                self.budget
                    .admit_resource(&call.resource, call.size, call.output, queued, rate)
            }
        };
        let charge = match admitted {
            Ok(c) => c,
            Err(r) => {
                let after = self.budget.take_retry_after();
                return self.reject_after(&call.req, r, Some(&call.resource), after);
            }
        };
        if call.logout
            && let Some(at) = &call.at
        {
            for sync in self.pending_where(|p| p.at.session == at.session) {
                let refusal =
                    Refusal::new(ErrorCode::StaleSession, "selection cancelled by logout");
                self.abandon(&sync, refusal, false);
            }
        }
        if let Some(log) = self.audit.as_mut()
            && let Some(tag) = call.audit
        {
            log.note(call.req.id.get(), tag);
        }
        let lane = Lane::Business {
            resource: call.resource.clone(),
            actor: call.at.map(|a| a.session),
        };
        let flight = Flight {
            resource: Some(call.resource),
            nonce: None,
            charge,
        };
        self.submit_by(
            &call.req,
            call.command,
            lane,
            call.cancelled,
            flight,
            call.deadline,
        )
    }

    /// `register`: a new instance replaces and fences the old one.
    fn register(
        &mut self,
        req: &Req,
        resource: ResourceName,
        instance: fsx_types::InstanceId,
        required: &[String],
    ) -> Result<(), End> {
        if required.iter().any(|m| !self.ctx.cfg.modules.contains(m)) {
            return self.reply_now(
                req,
                Err(Refusal::new(
                    ErrorCode::Unsupported,
                    "a required module is not enabled",
                )),
            );
        }
        let Some(configured) = self.ctx.cfg.resources.get(resource.as_str()) else {
            return self.reply_now(
                req,
                Err(Refusal::new(
                    ErrorCode::Forbidden,
                    "the resource is not configured for this world",
                )),
            );
        };
        let grants: HashSet<String> = configured.grants.iter().cloned().collect();
        let mut sorted: Vec<&String> = grants.iter().collect();
        sorted.sort();
        let mut value = json!({"grants": sorted});
        // The stashes it may open: the adapter delivers `inventory.container`
        // for those stashes only.
        if !configured.stashes.is_empty() {
            value["stashes"] = json!(configured.stashes);
        }
        if !configured.data_read.is_empty() {
            value["dataRead"] = json!(configured.data_read);
        }
        if self.ctx.cfg.adapter.ext.quick_calls {
            value["decides"] = json!(super::decided::methods(&self.ctx.cfg, configured));
        }
        if let Some(old) = self.instances.insert(
            resource,
            Instance {
                id: instance,
                grants,
                cancelled: fresh(),
            },
        ) {
            old.cancelled.store(true, Ordering::Release);
        }
        self.reply_now(req, Ok(value))
    }
}

/// A cancellation flag nothing else holds.
pub(super) fn fresh() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}
