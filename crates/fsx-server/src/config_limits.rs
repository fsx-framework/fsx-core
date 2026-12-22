// SPDX-License-Identifier: GPL-3.0-only
//! `[limits]`: the initial limits, each optional with a default and a
//! validated range, including the per-second admission rates.

use super::{ConfigError, fail};
use serde::{Deserialize, Serialize};

/// `[limits]` as written. Every field is optional; tests lower the timers.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawLimits {
    handshake_ms: Option<u64>,
    frame_ms: Option<u64>,
    ping_ms: Option<u64>,
    idle_ms: Option<u64>,
    drain_ms: Option<u64>,
    call_ms: Option<u64>,
    max_in_flight: Option<u64>,
    per_resource: Option<u64>,
    waiting: Option<u64>,
    queue: Option<u64>,
    pending_handshakes: Option<u64>,
    hydration_ms: Option<u64>,
    per_actor: Option<u64>,
    repair_ms: Option<u64>,
    outbound_bytes: Option<u64>,
    actor_mutations_per_s: Option<u64>,
    actor_mutation_burst: Option<u64>,
    resource_mutations_per_s: Option<u64>,
    resource_mutation_burst: Option<u64>,
    actor_reads_per_s: Option<u64>,
    actor_read_burst: Option<u64>,
    resource_reads_per_s: Option<u64>,
    resource_read_burst: Option<u64>,
}

/// Effective transport and executor limits.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct Limits {
    pub handshake_ms: u64,
    pub frame_ms: u64,
    pub ping_ms: u64,
    pub idle_ms: u64,
    pub drain_ms: u64,
    pub call_ms: u64,
    pub max_in_flight: u64,
    pub per_resource: u64,
    /// Calls that may wait for one of the places above instead of being
    /// refused; 0 refuses at once.
    pub waiting: u64,
    pub queue: u64,
    pub pending_handshakes: u64,
    pub hydration_ms: u64,
    /// Business requests in flight per actor (session).
    pub per_actor: u64,
    /// Time for the adapter to acknowledge a repair snapshot.
    pub repair_ms: u64,
    /// Ordered outbound bytes per link, including reservations and the
    /// writer's backlog.
    pub outbound_bytes: u64,
    /// Admission rate: token buckets for mutations and for fresh reads and
    /// lookups, per actor and per resource.
    pub rates: Rates,
}

/// One token bucket: `per_s` tokens a second, holding at most `burst`.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct Rate {
    pub per_s: u64,
    pub burst: u64,
}

/// The four admission buckets.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct Rates {
    pub actor_mutations: Rate,
    pub resource_mutations: Rate,
    pub actor_reads: Rate,
    pub resource_reads: Rate,
}

/// (name, default, min, max) for each limit, in `RawLimits` order. Read
/// bursts follow the mutation ratio of two seconds of tokens.
const LIMITS: [(&str, u64, u64, u64); 23] = [
    ("handshake_ms", 5_000, 100, 30_000),
    ("frame_ms", 2_000, 100, 30_000),
    ("ping_ms", 5_000, 50, 60_000),
    ("idle_ms", 15_000, 100, 120_000),
    ("drain_ms", 10_000, 0, 60_000),
    ("call_ms", 2_000, 100, 60_000),
    ("max_in_flight", 256, 1, 4_096),
    ("per_resource", 64, 1, 1_024),
    ("queue", 1_024, 1, 65_536),
    ("pending_handshakes", 16, 1, 64),
    ("hydration_ms", 10_000, 100, 60_000),
    ("per_actor", 4, 1, 1_024),
    ("repair_ms", 5_000, 100, 60_000),
    ("outbound_bytes", 33_554_432, 262_144, 67_108_864),
    ("actor_mutations_per_s", 10, 1, 100_000),
    ("actor_mutation_burst", 20, 1, 1_000_000),
    ("resource_mutations_per_s", 400, 1, 100_000),
    ("resource_mutation_burst", 800, 1, 1_000_000),
    ("actor_reads_per_s", 20, 1, 100_000),
    ("actor_read_burst", 40, 1, 1_000_000),
    ("resource_reads_per_s", 1_000, 1, 100_000),
    ("resource_read_burst", 2_000, 1, 1_000_000),
    ("waiting", 512, 0, 4_096),
];

pub(super) fn limits(raw: RawLimits) -> Result<Limits, ConfigError> {
    let given = [
        raw.handshake_ms,
        raw.frame_ms,
        raw.ping_ms,
        raw.idle_ms,
        raw.drain_ms,
        raw.call_ms,
        raw.max_in_flight,
        raw.per_resource,
        raw.queue,
        raw.pending_handshakes,
        raw.hydration_ms,
        raw.per_actor,
        raw.repair_ms,
        raw.outbound_bytes,
        raw.actor_mutations_per_s,
        raw.actor_mutation_burst,
        raw.resource_mutations_per_s,
        raw.resource_mutation_burst,
        raw.actor_reads_per_s,
        raw.actor_read_burst,
        raw.resource_reads_per_s,
        raw.resource_read_burst,
        raw.waiting,
    ];
    let mut v = [0u64; 23];
    for (i, ((name, default, min, max), value)) in LIMITS.iter().zip(given).enumerate() {
        let value = value.unwrap_or(*default);
        if !(*min..=*max).contains(&value) {
            return fail(format!("limits.{name} must be from {min} to {max}"));
        }
        v[i] = value;
    }
    let rate = |i: usize| Rate {
        per_s: v[i],
        burst: v[i + 1],
    };
    let l = Limits {
        handshake_ms: v[0],
        frame_ms: v[1],
        ping_ms: v[2],
        idle_ms: v[3],
        drain_ms: v[4],
        call_ms: v[5],
        max_in_flight: v[6],
        per_resource: v[7],
        waiting: v[22],
        queue: v[8],
        pending_handshakes: v[9],
        hydration_ms: v[10],
        per_actor: v[11],
        repair_ms: v[12],
        outbound_bytes: v[13],
        rates: Rates {
            actor_mutations: rate(14),
            resource_mutations: rate(16),
            actor_reads: rate(18),
            resource_reads: rate(20),
        },
    };
    if l.idle_ms <= l.ping_ms {
        return fail("limits.idle_ms must exceed limits.ping_ms");
    }
    if l.per_resource > l.max_in_flight {
        return fail("limits.per_resource cannot exceed limits.max_in_flight");
    }
    // Enforce the smaller bound; an actor never holds more than its resource
    // may.
    let l = Limits {
        per_actor: l.per_actor.min(l.per_resource),
        ..l
    };
    Ok(l)
}
