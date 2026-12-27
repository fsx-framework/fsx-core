// SPDX-License-Identifier: GPL-3.0-only
//! Admission rate: token buckets per actor and per resource, one pair for
//! mutations and one for fresh reads and lookups.
//!
//! A gameplay call takes one token from its actor's bucket and one from its
//! resource's bucket of the call's class, or neither: a request refused by
//! either bucket spends nothing. Tokens refill by elapsed time only and are
//! never refunded, not even when the admitted request is cancelled.
//! Lifecycle calls (selection and logout), binds, repairs, closes and
//! retirements are never rate-limited.
//!
//! Buckets are kept only while they are below their burst: a bucket that
//! has refilled is dropped by [`Rates::prune`], so the maps hold only the
//! actors and resources active within the last few seconds.

use crate::config::{Rate, Rates as Config};
use fsx_core::executor::Command;
use fsx_types::{ResourceName, SessionId};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// One token, in the micro-tokens a bucket counts.
const TOKEN: u64 = 1_000_000;

/// Which bucket pair a call draws from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Class {
    /// A command that may write: durable business methods, settlement and
    /// duty changes.
    Mutation,
    /// Fresh reads and lookups: lists, balances, offers, receipts.
    Read,
}

impl Class {
    /// The class of a gameplay call, or `None` for lifecycle calls, which
    /// are never rate-limited.
    pub fn of(command: &Command) -> Option<Class> {
        match command {
            Command::SelectCharacter { .. } | Command::Deselect { .. } => None,
            Command::SetDuty { .. } => Some(Class::Mutation),
            c if c.mutates() => Some(Class::Mutation),
            _ => Some(Class::Read),
        }
    }
}

/// Which bucket refused a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limited {
    Actor,
    Resource,
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    /// Micro-tokens held, at most `burst * TOKEN`.
    level: u64,
    last: Instant,
}

impl Bucket {
    fn full(rate: Rate, now: Instant) -> Bucket {
        Bucket {
            level: rate.burst.saturating_mul(TOKEN),
            last: now,
        }
    }

    fn refill(&mut self, rate: Rate, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last);
        let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        // `per_s` tokens a second is `per_s` micro-tokens a microsecond.
        self.level = self
            .level
            .saturating_add(micros.saturating_mul(rate.per_s))
            .min(rate.burst.saturating_mul(TOKEN));
        self.last = now;
    }

    /// Time until one token is available.
    fn wait(&self, rate: Rate) -> Duration {
        let missing = TOKEN.saturating_sub(self.level);
        Duration::from_micros(missing.div_ceil(rate.per_s.max(1)))
    }
}

/// A link's admission buckets.
#[derive(Debug)]
pub struct Rates {
    config: Config,
    actors: HashMap<(SessionId, Class), Bucket>,
    resources: HashMap<(ResourceName, Class), Bucket>,
}

impl Rates {
    pub fn new(config: Config) -> Rates {
        Rates {
            config,
            actors: HashMap::new(),
            resources: HashMap::new(),
        }
    }

    fn rates(&self, class: Class) -> (Rate, Rate) {
        match class {
            Class::Mutation => (self.config.actor_mutations, self.config.resource_mutations),
            Class::Read => (self.config.actor_reads, self.config.resource_reads),
        }
    }

    /// [`Rates::admit`] for a call with or without an actor: a
    /// resource-level read takes only its resource's token.
    pub fn admit_for(
        &mut self,
        resource: &ResourceName,
        actor: Option<&SessionId>,
        class: Class,
        now: Instant,
    ) -> Result<(), (Limited, Duration)> {
        let Some(actor) = actor else {
            let (_, resource_rate) = self.rates(class);
            let r = self
                .resources
                .entry((resource.clone(), class))
                .or_insert_with(|| Bucket::full(resource_rate, now));
            r.refill(resource_rate, now);
            if r.level < TOKEN {
                return Err((Limited::Resource, r.wait(resource_rate)));
            }
            r.level -= TOKEN;
            return Ok(());
        };
        let (actor_rate, resource_rate) = self.rates(class);
        let a = self
            .actors
            .entry((actor.clone(), class))
            .or_insert_with(|| Bucket::full(actor_rate, now));
        a.refill(actor_rate, now);
        let a_ok = a.level >= TOKEN;
        let a_wait = a.wait(actor_rate);
        let r = self
            .resources
            .entry((resource.clone(), class))
            .or_insert_with(|| Bucket::full(resource_rate, now));
        r.refill(resource_rate, now);
        if !a_ok {
            return Err((Limited::Actor, a_wait));
        }
        if r.level < TOKEN {
            return Err((Limited::Resource, r.wait(resource_rate)));
        }
        r.level -= TOKEN;
        if let Some(a) = self.actors.get_mut(&(actor.clone(), class)) {
            a.level -= TOKEN;
        }
        Ok(())
    }

    /// Take what is left of a mutation's tokens for a change the adapter
    /// answered itself: it is not refused, and the calls after it wait.
    pub fn charge(&mut self, resource: &ResourceName, actor: Option<&SessionId>, now: Instant) {
        let (actor_rate, resource_rate) = self.rates(Class::Mutation);
        let take = |bucket: &mut Bucket, rate: Rate| {
            bucket.refill(rate, now);
            bucket.level = bucket.level.saturating_sub(TOKEN);
        };
        if let Some(actor) = actor {
            let bucket = self
                .actors
                .entry((actor.clone(), Class::Mutation))
                .or_insert_with(|| Bucket::full(actor_rate, now));
            take(bucket, actor_rate);
        }
        let bucket = self
            .resources
            .entry((resource.clone(), Class::Mutation))
            .or_insert_with(|| Bucket::full(resource_rate, now));
        take(bucket, resource_rate);
    }

    /// Drop every bucket that has refilled to its burst: it would be
    /// recreated full.
    pub fn prune(&mut self, now: Instant) {
        let config = self.config;
        let rates = |class: Class| match class {
            Class::Mutation => (config.actor_mutations, config.resource_mutations),
            Class::Read => (config.actor_reads, config.resource_reads),
        };
        let full = |b: &mut Bucket, rate: Rate| {
            b.refill(rate, now);
            b.level >= rate.burst.saturating_mul(TOKEN)
        };
        self.actors.retain(|(_, c), b| !full(b, rates(*c).0));
        self.resources.retain(|(_, c), b| !full(b, rates(*c).1));
    }
}
