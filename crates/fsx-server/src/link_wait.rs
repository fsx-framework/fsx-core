// SPDX-License-Identifier: GPL-3.0-only
//! Admission: calls that found their capacity taken wait here for a place,
//! inside their own budget, instead of being refused.
//!
//! Only a full capacity (link, resource, player or outbound reservation)
//! waits. A rate limit or too many request bytes still refuse at once, and
//! so does a call that finds no room here: the line is bounded in total
//! (`limits.waiting`), per resource (half of it) and per player, so nobody
//! can fill it for the others. A waiting call has not started, holds no
//! reservation, has paid its rate token and counts its request bytes.
//!
//! Calls of one resource and player keep their order: while one waits, the
//! next ones wait behind it. Across those lanes the oldest call that fits
//! goes first.

use crate::wire::Req;
use fsx_core::executor::{At, Command};
use fsx_types::{ResourceName, SessionId};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Waiting calls one player may have, as a multiple of `limits.per_actor`:
/// room for every resource to load a character at login.
const ACTOR_FACTOR: usize = 8;

/// A checked call, ready for admission.
pub(super) struct Call {
    pub(super) req: Req,
    /// Request bytes and reserved reply bytes.
    pub(super) size: usize,
    pub(super) output: usize,
    pub(super) resource: ResourceName,
    pub(super) at: Option<At>,
    pub(super) logout: bool,
    pub(super) command: Command,
    pub(super) cancelled: Arc<AtomicBool>,
    pub(super) audit: Option<crate::audit::Tag>,
    /// Latest start, counted from the call's arrival.
    pub(super) deadline: Instant,
    /// Whether it took its rate token, as every waiting call has.
    pub(super) paid: bool,
}

type Lane = (ResourceName, Option<SessionId>);

impl Call {
    fn lane(&self) -> Lane {
        (
            self.resource.clone(),
            self.at.as_ref().map(|a| a.session.clone()),
        )
    }
}

#[derive(Default)]
pub(super) struct Line {
    calls: VecDeque<Call>,
    lanes: HashMap<Lane, usize>,
    resources: HashMap<ResourceName, usize>,
    actors: HashMap<SessionId, usize>,
    bytes: usize,
    max: usize,
    per_actor: usize,
    /// Calls that had to wait, for diagnostics.
    pub(super) waited: u64,
}

fn drop_one<K: std::hash::Hash + Eq>(counts: &mut HashMap<K, usize>, key: &K) {
    if let Some(n) = counts.get_mut(key) {
        *n -= 1;
        if *n == 0 {
            counts.remove(key);
        }
    }
}

impl Line {
    pub(super) fn new(max: usize, per_actor: usize) -> Line {
        Line {
            max,
            per_actor: per_actor.saturating_mul(ACTOR_FACTOR),
            ..Line::default()
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }

    pub(super) fn len(&self) -> usize {
        self.calls.len()
    }

    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    /// Whether an earlier call of the same resource and player waits.
    pub(super) fn behind(&self, call: &Call) -> bool {
        !self.lanes.is_empty() && self.lanes.contains_key(&call.lane())
    }

    /// Whether `call` may wait.
    pub(super) fn has_room(&self, call: &Call) -> bool {
        self.calls.len() < self.max
            && self.resources.get(&call.resource).copied().unwrap_or(0) < self.max.div_ceil(2)
            && call
                .at
                .as_ref()
                .is_none_or(|a| self.actors.get(&a.session).copied().unwrap_or(0) < self.per_actor)
    }

    pub(super) fn push(&mut self, call: Call) {
        *self.lanes.entry(call.lane()).or_default() += 1;
        *self.resources.entry(call.resource.clone()).or_default() += 1;
        if let Some(a) = &call.at {
            *self.actors.entry(a.session.clone()).or_default() += 1;
        }
        self.bytes += call.size;
        self.waited += 1;
        self.calls.push_back(call);
    }

    fn forget(&mut self, call: &Call) {
        drop_one(&mut self.lanes, &call.lane());
        drop_one(&mut self.resources, &call.resource);
        if let Some(a) = &call.at {
            drop_one(&mut self.actors, &a.session);
        }
        self.bytes -= call.size;
    }

    /// Take every call that is cancelled or past its deadline.
    pub(super) fn take_dead(&mut self, now: Instant) -> Vec<Call> {
        self.take(|c| c.cancelled.load(Ordering::Acquire) || now > c.deadline)
    }

    /// Take every call.
    pub(super) fn take_all(&mut self) -> Vec<Call> {
        self.take(|_| true)
    }

    fn take(&mut self, wanted: impl Fn(&Call) -> bool) -> Vec<Call> {
        if !self.calls.iter().any(&wanted) {
            return Vec::new();
        }
        let (out, keep): (Vec<Call>, Vec<Call>) = std::mem::take(&mut self.calls)
            .into_iter()
            .partition(wanted);
        self.calls = keep.into();
        for call in &out {
            self.forget(call);
        }
        out
    }

    /// Take the oldest call that `fits`, skipping lanes with an earlier
    /// call that does not. `fits` answers `None` when nothing at all can.
    pub(super) fn next(&mut self, fits: impl Fn(&Call) -> Option<bool>) -> Option<Call> {
        let mut blocked: HashSet<Lane> = HashSet::new();
        let mut found = None;
        for (i, call) in self.calls.iter().enumerate() {
            let lane = call.lane();
            if blocked.contains(&lane) {
                continue;
            }
            if fits(call)? {
                found = Some(i);
                break;
            }
            blocked.insert(lane);
        }
        let call = self.calls.remove(found?)?;
        self.forget(&call);
        Some(call)
    }
}
