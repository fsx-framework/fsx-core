// SPDX-License-Identifier: GPL-3.0-only
//! Admission for one link.
//!
//! Every request is charged by count **and** bytes before it is queued:
//!
//! - Gameplay calls: the link total, the resource and the actor (session)
//!   in-flight counts, and the queued request bytes.
//! - Lifecycle and repair: separate slots and request bytes, so gameplay
//!   pressure cannot crowd them out.
//! - Outbound: the worst-case frames the request can produce (its result,
//!   any snapshot and any change batch) are reserved from the link's
//!   ordered outbound budget, which also holds the writer's backlog. A
//!   frame never exceeds the negotiated limit, so a reservation of whole
//!   frames is a true bound. Fixed-shape output (receipts, scalars, errors,
//!   snapshots and batches of bounded fields) is bounded by the smallest
//!   frame any adapter may negotiate; list results by a full frame.
//!   Gameplay may reserve only up to the budget less a control headroom
//!   (one eighth), and each resource only its share of that, so one
//!   resource cannot take the space another needs.
//!
//! - Rate: a gameplay call that would otherwise be admitted takes a token
//!   from its actor's and its resource's bucket for its class
//!   (`link_rate.rs`).
//!
//! A request that cannot get all of its capacity is refused `OVERLOADED`
//! before execution, and every refusal is counted by reason for the
//! operator. Capacity is released exactly once, when the request's last frame
//! is queued or it is abandoned.

use super::rate::{Class, Limited, Rates};
use crate::config::Limits;
use fsx_core::outcome::Refusal;
use fsx_types::{ErrorCode, ResourceName, SessionId};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// The smallest frame an adapter may negotiate, plus its header: the bound
/// for every fixed-shape output frame.
pub const SMALL_FRAME: usize = crate::serve::MIN_FRAME as usize + 4;
/// Queued request bytes for gameplay and for lifecycle work.
pub const BUSINESS_REQUEST_BYTES: usize = 4 * 1024 * 1024;
pub const CONTROL_REQUEST_BYTES: usize = 1024 * 1024;
/// Lifecycle requests in flight, separate from business capacity.
pub const CONTROL_SLOTS: usize = 64;

/// What a request holds from admission until its last frame.
#[derive(Debug)]
pub struct Charge {
    /// A gameplay call's resource and actor; a resource-level read has no
    /// actor.
    business: Option<(ResourceName, Option<SessionId>)>,
    /// A change the adapter decided: held outside the slots.
    decided: bool,
    inbound: usize,
    /// Outbound bytes still reserved.
    outbound: usize,
}

/// Refusals before execution, by reason.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rejected {
    pub in_flight: u64,
    pub resource: u64,
    pub actor: u64,
    pub request_bytes: u64,
    pub outbound: u64,
    pub control_slots: u64,
    pub control_bytes: u64,
    pub draining: u64,
    /// Refused by the actor's or the resource's token bucket.
    pub rate_actor: u64,
    pub rate_resource: u64,
}

impl Rejected {
    pub fn total(&self) -> u64 {
        self.in_flight
            + self.resource
            + self.actor
            + self.request_bytes
            + self.outbound
            + self.control_slots
            + self.control_bytes
            + self.draining
            + self.rate_actor
            + self.rate_resource
    }

    pub fn to_json(self) -> Value {
        json!({
            "inFlight": self.in_flight, "resource": self.resource, "actor": self.actor,
            "requestBytes": self.request_bytes, "outbound": self.outbound,
            "controlSlots": self.control_slots, "controlBytes": self.control_bytes,
            "draining": self.draining, "rateActor": self.rate_actor,
            "rateResource": self.rate_resource,
        })
    }
}

/// A capacity with no place left for a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Full {
    InFlight,
    Resource,
    Actor,
    RequestBytes,
    Outbound,
}

#[derive(Debug, Default)]
struct PerResource {
    count: usize,
    reserved: usize,
}

/// One link's admission state.
#[derive(Debug)]
pub struct Budget {
    max_in_flight: usize,
    per_resource: usize,
    per_actor: usize,
    total: usize,
    business_pool: usize,
    resource_share: usize,
    business: usize,
    control: usize,
    resources: HashMap<ResourceName, PerResource>,
    actors: HashMap<SessionId, usize>,
    inbound_business: usize,
    inbound_control: usize,
    reserved: usize,
    rates: Rates,
    /// How long the last rate refusal asks the caller to wait.
    retry_after: Option<Duration>,
    pub rejected: Rejected,
    /// Frames that outgrew their reservation (a bound to revisit).
    pub over_reservation: u64,
}

fn overloaded(message: &'static str) -> Refusal {
    Refusal::new(ErrorCode::Overloaded, message)
}

impl Budget {
    pub fn new(limits: &Limits, max_frame: usize) -> Budget {
        let total = limits.outbound_bytes as usize;
        let business_pool = total - total / 8;
        let max_in_flight = limits.max_in_flight as usize;
        let per_resource = limits.per_resource as usize;
        // A resource's share of the gameplay budget follows its share of the
        // count limit, but always fits two full frames.
        let share = business_pool / max_in_flight.max(1) * per_resource;
        let resource_share = share.max(2 * (max_frame + 4)).min(business_pool);
        Budget {
            max_in_flight,
            per_resource,
            per_actor: limits.per_actor as usize,
            total,
            business_pool,
            resource_share,
            business: 0,
            control: 0,
            resources: HashMap::new(),
            actors: HashMap::new(),
            inbound_business: 0,
            inbound_control: 0,
            reserved: 0,
            rates: Rates::new(limits.rates),
            retry_after: None,
            rejected: Rejected::default(),
            over_reservation: 0,
        }
    }

    /// Admit a gameplay call of `inbound` request bytes that may produce
    /// `outbound` bytes, with `queued` bytes in the writer's backlog. A call
    /// with a rate class also needs a token at `now`; lifecycle calls have
    /// none.
    pub fn admit_business(
        &mut self,
        resource: &ResourceName,
        actor: &SessionId,
        inbound: usize,
        outbound: usize,
        queued: usize,
        rate: Option<(Class, Instant)>,
    ) -> Result<Charge, Refusal> {
        self.admit_gameplay(resource, Some(actor), inbound, outbound, queued, rate)
    }

    /// [`Budget::admit_business`] for a resource-level read without an
    /// actor: only the link and resource counts and the resource's rate
    /// apply.
    pub fn admit_resource(
        &mut self,
        resource: &ResourceName,
        inbound: usize,
        outbound: usize,
        queued: usize,
        rate: Option<(Class, Instant)>,
    ) -> Result<Charge, Refusal> {
        self.admit_gameplay(resource, None, inbound, outbound, queued, rate)
    }

    /// The capacity a gameplay call would not fit in, if any. Counts
    /// nothing and spends nothing.
    pub fn full(
        &self,
        resource: &ResourceName,
        actor: Option<&SessionId>,
        inbound: usize,
        outbound: usize,
        queued: usize,
    ) -> Option<Full> {
        let r = self.resources.get(resource);
        let (count, reserved) = r.map_or((0, 0), |r| (r.count, r.reserved));
        if self.business >= self.max_in_flight {
            Some(Full::InFlight)
        } else if count >= self.per_resource {
            Some(Full::Resource)
        } else if actor.is_some_and(|a| self.actors.get(a).copied().unwrap_or(0) >= self.per_actor)
        {
            Some(Full::Actor)
        } else if self.inbound_business + inbound > BUSINESS_REQUEST_BYTES {
            Some(Full::RequestBytes)
        } else if queued + self.reserved + outbound > self.business_pool
            || reserved + outbound > self.resource_share
        {
            Some(Full::Outbound)
        } else {
            None
        }
    }

    /// Count one refusal for a full capacity.
    pub fn refuse(&mut self, full: Full) -> Refusal {
        let (counter, message) = match full {
            Full::InFlight => (&mut self.rejected.in_flight, "too many requests in flight"),
            Full::Resource => (
                &mut self.rejected.resource,
                "too many requests in flight for this resource",
            ),
            Full::Actor => (
                &mut self.rejected.actor,
                "too many requests in flight for this player",
            ),
            Full::RequestBytes => (
                &mut self.rejected.request_bytes,
                "too many request bytes queued",
            ),
            Full::Outbound => (
                &mut self.rejected.outbound,
                "outbound capacity is reserved; read pending results",
            ),
        };
        *counter += 1;
        overloaded(message)
    }

    /// Take the call's token from its actor's and its resource's bucket.
    /// A call that waits for a place pays on arrival, so a caller over its
    /// rate is refused at once and cannot fill the line.
    pub fn pay_rate(
        &mut self,
        resource: &ResourceName,
        actor: Option<&SessionId>,
        class: Class,
        now: Instant,
    ) -> Result<(), Refusal> {
        self.retry_after = None;
        let Err((limited, wait)) = self.rates.admit_for(resource, actor, class, now) else {
            return Ok(());
        };
        self.retry_after = Some(wait);
        Err(match limited {
            Limited::Actor => {
                self.rejected.rate_actor += 1;
                overloaded("rate limit reached for this player")
            }
            Limited::Resource => {
                self.rejected.rate_resource += 1;
                overloaded("rate limit reached for this resource")
            }
        })
    }

    fn admit_gameplay(
        &mut self,
        resource: &ResourceName,
        actor: Option<&SessionId>,
        inbound: usize,
        outbound: usize,
        queued: usize,
        rate: Option<(Class, Instant)>,
    ) -> Result<Charge, Refusal> {
        self.retry_after = None;
        if let Some(full) = self.full(resource, actor, inbound, outbound, queued) {
            return Err(self.refuse(full));
        }
        if let Some((class, now)) = rate {
            self.pay_rate(resource, actor, class, now)?;
        }
        self.business += 1;
        let entry = self.resources.entry(resource.clone()).or_default();
        entry.count += 1;
        entry.reserved += outbound;
        if let Some(a) = actor {
            *self.actors.entry(a.clone()).or_default() += 1;
        }
        self.inbound_business += inbound;
        self.reserved += outbound;
        Ok(Charge {
            business: Some((resource.clone(), actor.cloned())),
            decided: false,
            inbound,
            outbound,
        })
    }

    /// Admit lifecycle or repair work. It may use the whole outbound
    /// budget, including the headroom gameplay cannot reserve.
    pub fn admit_control(
        &mut self,
        inbound: usize,
        outbound: usize,
        queued: usize,
    ) -> Result<Charge, Refusal> {
        if self.control >= CONTROL_SLOTS {
            self.rejected.control_slots += 1;
            return Err(overloaded("lifecycle capacity is full"));
        }
        if self.inbound_control + inbound > CONTROL_REQUEST_BYTES
            || queued + self.reserved + outbound > self.total
        {
            self.rejected.control_bytes += 1;
            return Err(overloaded("lifecycle capacity is full"));
        }
        self.control += 1;
        self.inbound_control += inbound;
        self.reserved += outbound;
        Ok(Charge {
            business: None,
            decided: false,
            inbound,
            outbound,
        })
    }

    /// Admit a change the adapter already answered: never refused, and
    /// counted apart, so it takes no room from lifecycle work. The adapter
    /// bounds how many it has open. It pays its rate, so that the
    /// calls after it wait.
    pub fn admit_decided(
        &mut self,
        resource: &ResourceName,
        actor: Option<&SessionId>,
        now: Instant,
    ) -> Charge {
        self.rates.charge(resource, actor, now);
        self.reserved += SMALL_FRAME;
        Charge {
            business: None,
            decided: true,
            inbound: 0,
            outbound: SMALL_FRAME,
        }
    }

    /// Whether `bytes` more request bytes fit beside those in flight.
    pub fn request_room(&self, bytes: usize) -> bool {
        self.inbound_business + bytes <= BUSINESS_REQUEST_BYTES
    }

    /// The wait a rate refusal asks for, once.
    pub fn take_retry_after(&mut self) -> Option<Duration> {
        self.retry_after.take()
    }

    /// Forget rate buckets that have refilled.
    pub fn prune_rates(&mut self, now: Instant) {
        self.rates.prune(now);
    }

    /// Count a refusal made because the core is draining.
    pub fn refused_draining(&mut self) {
        self.rejected.draining += 1;
    }

    /// Spend a frame of `size` bytes from `charge`'s reservation. Returns
    /// whether the frame still fits the budget with `queued` backlog; a
    /// frame beyond its reservation is counted.
    pub fn spend(&mut self, charge: &mut Charge, size: usize, queued: usize) -> bool {
        let take = size.min(charge.outbound);
        charge.outbound -= take;
        self.reserved -= take;
        if let Some((resource, _)) = &charge.business
            && let Some(r) = self.resources.get_mut(resource)
        {
            r.reserved -= take;
        }
        if take < size {
            self.over_reservation += 1;
        }
        self.fits(queued, size)
    }

    /// Whether a frame of `size` bytes fits beside the backlog and every
    /// reservation.
    pub fn fits(&self, queued: usize, size: usize) -> bool {
        queued + self.reserved + size <= self.total
    }

    /// Return everything `charge` still holds.
    pub fn release(&mut self, charge: Charge) {
        self.reserved -= charge.outbound;
        match charge.business {
            Some((resource, actor)) => {
                self.business -= 1;
                self.inbound_business -= charge.inbound;
                if let Some(r) = self.resources.get_mut(&resource) {
                    r.count -= 1;
                    r.reserved -= charge.outbound;
                    if r.count == 0 {
                        self.resources.remove(&resource);
                    }
                }
                if let Some(n) = actor.as_ref().and_then(|a| self.actors.get_mut(a)) {
                    *n -= 1;
                    if *n == 0
                        && let Some(a) = &actor
                    {
                        self.actors.remove(a);
                    }
                }
            }
            None => {
                if !charge.decided {
                    self.control -= 1;
                }
                self.inbound_control -= charge.inbound;
            }
        }
    }

    /// Current pressure, for diagnostics.
    pub fn gauges(&self, queued: usize) -> Value {
        json!({
            "business": self.business, "control": self.control,
            "requestBytes": self.inbound_business + self.inbound_control,
            "outboundQueued": queued, "outboundReserved": self.reserved,
            "outboundLimit": self.total,
        })
    }
}
