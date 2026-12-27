// SPDX-License-Identifier: GPL-3.0-only
//! The executor's waiting work.
//!
//! Three lanes, served in this order whenever the executor selects work:
//!
//! 1. **Fences**: connection and session closes. Never refused by load or
//!    deadlines; every pending fence is applied before the next job.
//! 2. **Control**: lifecycle and repair work, FIFO, with its own capacity
//!    so gameplay pressure cannot crowd it out.
//! 3. **Business**: gameplay, FIFO within one resource and actor lane.
//!    The executor round-robins active resources, then the actors within
//!    each resource, so one saturated resource or actor cannot starve
//!    another's eligible work. Lanes whose next job only reads go ahead of
//!    lanes whose next job writes, at most [`READS_AHEAD`] times in a row
//!    while a write waits: a read is short, and need not sit behind a burst
//!    of writes it does not depend on. Execution order is assigned at
//!    selection; no arrival order is promised across lanes.
//!
//! Each lane is bounded by count. Request bytes and outbound reservations
//! are charged by the transport before a job reaches this queue.

use crate::executor::{At, Job};
use fsx_types::{ConnectionNonce, ResourceName, SessionId};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// Where a job waits.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Lane {
    /// Lifecycle and repair, selected before any gameplay.
    Control,
    /// Gameplay for one resource and actor (the session, when known).
    Business {
        resource: ResourceName,
        actor: Option<SessionId>,
    },
}

/// A close that the executor applies before selecting more work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fence {
    /// Every generation of the binding with this connection nonce.
    Connection(ConnectionNonce),
    /// The binding of this session, if that generation is still current.
    Session(At),
}

/// A queued job and, while executor timing is on, when it was admitted.
#[derive(Debug)]
pub(crate) struct Queued {
    pub(crate) job: Job,
    pub(crate) since: Option<Instant>,
    /// Keeps its turn among writes: it is not a pure read.
    writes: bool,
}

/// Reads that may pass waiting writes before one write runs.
const READS_AHEAD: u32 = 4;

/// A business lane: its resource and actor.
type Key = (ResourceName, Option<SessionId>);

/// Whose turn it is: resources round-robin, then the actors within each.
/// Every lane with work is in exactly one `Turns`, by its next job.
#[derive(Debug, Default)]
struct Turns {
    order: VecDeque<ResourceName>,
    actors: HashMap<ResourceName, VecDeque<Option<SessionId>>>,
}

impl Turns {
    fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// Give the lane the last turn.
    fn add(&mut self, (resource, actor): Key) {
        let actors = self.actors.entry(resource.clone()).or_default();
        if actors.is_empty() {
            self.order.push_back(resource);
        }
        actors.push_back(actor);
    }

    /// The lane whose turn it is, taken out.
    fn next(&mut self) -> Option<Key> {
        let resource = self.order.pop_front()?;
        let actors = self.actors.get_mut(&resource)?;
        let actor = actors.pop_front()?;
        if actors.is_empty() {
            self.actors.remove(&resource);
        } else {
            self.order.push_back(resource.clone());
        }
        Some((resource, actor))
    }
}

/// Queued jobs by lane, bounded by count per class.
#[derive(Debug)]
pub(crate) struct Queue {
    control: VecDeque<Queued>,
    lanes: HashMap<Key, VecDeque<Queued>>,
    reads: Turns,
    writes: Turns,
    /// Reads selected since the last write, while one waited.
    ahead: u32,
    business: usize,
    capacity: usize,
}

impl Queue {
    /// Each class (control, business) holds at most `capacity` jobs.
    pub(crate) fn new(capacity: usize) -> Queue {
        Queue {
            control: VecDeque::new(),
            lanes: HashMap::new(),
            reads: Turns::default(),
            writes: Turns::default(),
            ahead: 0,
            business: 0,
            capacity: capacity.max(1),
        }
    }

    /// Queue `job` in `lane`, admitted at `since` when timing is on. Gives
    /// the job back when that class is full.
    #[must_use]
    pub(crate) fn push(&mut self, lane: Lane, job: Job, since: Option<Instant>) -> Option<Job> {
        let writes = !job.command.only_reads();
        let queued = Queued { job, since, writes };
        match lane {
            Lane::Control => {
                if self.control.len() >= self.capacity && !queued.job.command.is_settled() {
                    return Some(queued.job);
                }
                self.control.push_back(queued);
            }
            Lane::Business { resource, actor } => {
                if self.business >= self.capacity {
                    return Some(queued.job);
                }
                let key = (resource, actor);
                let lane = self.lanes.entry(key.clone()).or_default();
                let first = lane.is_empty();
                lane.push_back(queued);
                self.business += 1;
                if first {
                    self.turns(writes).add(key);
                }
            }
        }
        None
    }

    fn turns(&mut self, writes: bool) -> &mut Turns {
        if writes {
            &mut self.writes
        } else {
            &mut self.reads
        }
    }

    /// The next job: control first, then a read or a write, each from the
    /// next resource in turn and that resource's next actor in turn.
    pub(crate) fn pop(&mut self) -> Option<Queued> {
        if let Some(job) = self.control.pop_front() {
            return Some(job);
        }
        let write_waits = !self.writes.is_empty();
        let write = write_waits && (self.reads.is_empty() || self.ahead >= READS_AHEAD);
        self.ahead = if write || !write_waits {
            0
        } else {
            self.ahead + 1
        };
        let key = self.turns(write).next()?;
        let lane = self.lanes.get_mut(&key)?;
        let job = lane.pop_front()?;
        self.business -= 1;
        match lane.front().map(|next| next.writes) {
            Some(writes) => self.turns(writes).add(key),
            None => {
                self.lanes.remove(&key);
            }
        }
        Some(job)
    }

    /// Remove every queued job whose caller cancelled it, such as a retired
    /// resource instance's, so its capacity unwinds at once.
    pub(crate) fn take_cancelled(&mut self) -> Vec<Job> {
        let mut out: Vec<Job> = Vec::new();
        let mut sweep = |jobs: &mut VecDeque<Queued>| {
            for queued in std::mem::take(jobs) {
                if queued.job.cancelled.load(Ordering::Acquire) {
                    out.push(queued.job);
                } else {
                    jobs.push_back(queued);
                }
            }
        };
        sweep(&mut self.control);
        // In turn order, so the answers are deterministic. A lane's next
        // job may change, so each lane takes its turn anew.
        let (mut reads, mut writes) = (
            std::mem::take(&mut self.reads),
            std::mem::take(&mut self.writes),
        );
        self.business = 0;
        while let Some(key) = reads.next().or_else(|| writes.next()) {
            let Some(lane) = self.lanes.get_mut(&key) else {
                continue;
            };
            sweep(lane);
            self.business += lane.len();
            match lane.front().map(|next| next.writes) {
                Some(writes) => self.turns(writes).add(key),
                None => {
                    self.lanes.remove(&key);
                }
            }
        }
        out
    }

    /// Queued (control, business) job counts.
    pub(crate) fn lens(&self) -> (usize, usize) {
        (self.control.len(), self.business)
    }
}

/// Executor counters for diagnostics. Every refusal the executor makes is
/// counted once.
#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub(crate) queue_full: AtomicU64,
    pub(crate) deadline: AtomicU64,
    pub(crate) cancelled: AtomicU64,
    pub(crate) stopped: AtomicU64,
    pub(crate) fences: AtomicU64,
    pub(crate) executed: AtomicU64,
}

impl Counters {
    pub(crate) fn bump(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// A snapshot of the executor's counters and queue depths.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Jobs refused `OVERLOADED` because their lane was full.
    pub queue_full: u64,
    /// Jobs refused `DEADLINE_EXCEEDED` before they started.
    pub deadline: u64,
    /// Jobs whose caller cancelled them before they started.
    pub cancelled: u64,
    /// Jobs refused `UNAVAILABLE` because the executor stopped or faulted.
    pub stopped: u64,
    /// Connection and session fences applied.
    pub fences: u64,
    /// Jobs that ran.
    pub executed: u64,
    /// Jobs waiting now, by class.
    pub queued_control: usize,
    pub queued_business: usize,
}

impl Stats {
    pub(crate) fn read(c: &Counters, (control, business): (usize, usize)) -> Stats {
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        Stats {
            queue_full: get(&c.queue_full),
            deadline: get(&c.deadline),
            cancelled: get(&c.cancelled),
            stopped: get(&c.stopped),
            fences: get(&c.fences),
            executed: get(&c.executed),
            queued_control: control,
            queued_business: business,
        }
    }
}
