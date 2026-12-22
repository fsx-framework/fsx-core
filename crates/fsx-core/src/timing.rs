// SPDX-License-Identifier: GPL-3.0-only
//! Opt-in executor timing for diagnostics.
//!
//! Off by default. While off, the executor reads one relaxed flag per job
//! and per view refresh and records nothing; no clock is read. While on,
//! every executed job adds its queue wait (from admission to selection) and
//! its work time (from selection to its answer, view batches and events
//! included) under its command's static label, and every view refresh adds
//! its duration and the fields it reread.
//!
//! Labels are static command names, so the table is bounded by the command
//! set; no player, session or operation identifier is ever recorded.
//! Durations go into power-of-two microsecond buckets: a percentile read
//! from them is the bucket's upper bound, an attribution aid only.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Bucket `i` holds durations below `2^i` microseconds (bucket 0 below 1
/// µs); the last bucket holds everything longer.
pub const BUCKETS: usize = 24;

/// A bounded duration distribution.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Histogram {
    pub count: u64,
    pub sum_ns: u64,
    pub max_ns: u64,
    pub buckets: [u64; BUCKETS],
}

impl Histogram {
    pub fn record(&mut self, d: Duration) {
        let ns = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        self.count = self.count.saturating_add(1);
        self.sum_ns = self.sum_ns.saturating_add(ns);
        self.max_ns = self.max_ns.max(ns);
        let us = ns / 1000;
        // 0 µs -> 0, 1 µs -> 1, 2..3 µs -> 2, ... (bit length of the µs).
        let bucket = (u64::BITS - us.leading_zeros()) as usize;
        self.buckets[bucket.min(BUCKETS - 1)] += 1;
    }

    /// Mean in nanoseconds, or 0 when empty.
    pub fn mean_ns(&self) -> u64 {
        self.sum_ns.checked_div(self.count).unwrap_or(0)
    }
}

/// One command label's totals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    /// Admission to selection.
    pub queue: Histogram,
    /// Selection to answer: execution, view refresh and publication.
    pub work: Histogram,
}

/// View refresh totals: how much projection work commits caused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Projection {
    /// Views rebuilt, one per character per refresh.
    pub views: u64,
    /// Field values reread from storage or the roster.
    pub fields_read: u64,
    /// Views whose values changed and published an update.
    pub updates: u64,
    /// Time spent rereading and comparing, per refresh call.
    pub refresh: Histogram,
}

/// A snapshot of the timing tables.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub enabled: bool,
    /// Per command label, in label order.
    pub commands: Vec<(&'static str, Totals)>,
    pub projection: Projection,
}

#[derive(Debug, Default)]
pub(crate) struct Timings {
    enabled: AtomicBool,
    commands: Mutex<BTreeMap<&'static str, Totals>>,
    projection: Mutex<Projection>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Timings {
    /// One relaxed load: the only cost while timing is off.
    pub(crate) fn on(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub(crate) fn set(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
    }

    pub(crate) fn job(&self, label: &'static str, queue: Option<Duration>, work: Duration) {
        let mut t = lock(&self.commands);
        let e = t.entry(label).or_default();
        if let Some(q) = queue {
            e.queue.record(q);
        }
        e.work.record(work);
    }

    pub(crate) fn refresh(&self, views: u64, fields_read: u64, updates: u64, took: Duration) {
        let mut p = lock(&self.projection);
        p.views = p.views.saturating_add(views);
        p.fields_read = p.fields_read.saturating_add(fields_read);
        p.updates = p.updates.saturating_add(updates);
        p.refresh.record(took);
    }

    pub(crate) fn report(&self) -> Report {
        Report {
            enabled: self.on(),
            commands: lock(&self.commands).iter().map(|(k, v)| (*k, *v)).collect(),
            projection: *lock(&self.projection),
        }
    }
}
