// SPDX-License-Identifier: GPL-3.0-only
//! The executor thread, its handle and its waiting work.
//!
//! Submitters queue jobs into lanes (`crate::queue`); the thread selects
//! one at a time. Fences (closes) are never refused by load and are applied
//! before every selection. A full lane refuses with `OVERLOADED`, a stopped
//! or faulted executor with `UNAVAILABLE`; both before execution, with the
//! job's reply called and the refusal counted.

use super::{Clock, Ids, Job, Response, Worker, refused};
use crate::hold::Hold;
use crate::outcome::{Fault, Refusal};
use crate::queue::{Counters, Fence, Lane, Queue, Queued, Stats};
use crate::registry::Registry;
use crate::storage::Storage;
use crate::timing::{Report, Timings};
use fsx_types::{ConnectionNonce, EraId, ErrorCode};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

/// Pending fences allowed before a close refuses. Far above any real number
/// of connections; reaching it means the executor is not running.
pub const MAX_PENDING_CLOSES: usize = 65_536;

#[derive(Debug)]
struct Waiting {
    queue: Queue,
    fences: VecDeque<Fence>,
    /// Set by `shutdown`: finish what is queued, then stop.
    stop: bool,
}

#[derive(Debug)]
pub(super) struct Shared {
    /// Set once by the executor thread on its first fault or panic.
    fatal: Mutex<Option<Fault>>,
    stopped: AtomicBool,
    waiting: Mutex<Waiting>,
    wake: Condvar,
    counters: Counters,
    /// Opt-in queue and work time per command (`crate::timing`).
    pub(super) timings: Timings,
}

/// Submit work to the executor. Cloneable; the thread stops on `shutdown`.
#[derive(Clone, Debug)]
pub struct Handle {
    shared: Arc<Shared>,
}

/// The running executor thread.
#[derive(Debug)]
pub struct Executor {
    handle: Handle,
    thread: Option<JoinHandle<()>>,
}

impl Executor {
    /// Start the executor thread. Control and business work may each hold
    /// `capacity` queued jobs.
    pub fn start<S: Storage + Send + 'static>(
        storage: S,
        era: EraId,
        ids: Box<dyn Ids>,
        clock: Box<dyn Clock>,
        capacity: usize,
    ) -> std::io::Result<Executor> {
        let shared = Arc::new(Shared {
            fatal: Mutex::new(None),
            stopped: AtomicBool::new(false),
            waiting: Mutex::new(Waiting {
                queue: Queue::new(capacity),
                fences: VecDeque::new(),
                stop: false,
            }),
            wake: Condvar::new(),
            counters: Counters::default(),
            timings: Timings::default(),
        });
        let worker = Worker {
            storage,
            era,
            ids,
            clock,
            registry: Registry::new(),
            shared: shared.clone(),
            sink: None,
            containers: None,
            data: None,
            vehicles: None,
            money: None,
            identity: None,
            requires: None,
            ledger_seen: None,
            decided: None,
            hold: None,
        };
        let thread = std::thread::Builder::new()
            .name("fsx-executor".into())
            .spawn(move || worker.run())?;
        Ok(Executor {
            handle: Handle { shared },
            thread: Some(thread),
        })
    }

    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }

    /// Stop after the jobs already queued, and join the thread.
    pub fn shutdown(mut self) {
        self.stop_and_join();
    }

    fn stop_and_join(&mut self) {
        lock(&self.handle.shared.waiting).stop = true;
        self.handle.shared.wake.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Executor {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

impl Handle {
    /// Queue a lifecycle job without waiting: [`Handle::submit_in`] on the
    /// control lane. Callers without lanes (offline tools, tests) use this.
    pub fn submit(&self, job: Job) -> Result<(), Refusal> {
        self.submit_in(Lane::Control, job)
    }

    /// Queue a job in `lane` without waiting. A full lane is `OVERLOADED`; a
    /// stopped or faulted executor is `UNAVAILABLE`. On refusal nothing
    /// executed, the job's reply has already been called with the refusal,
    /// and the refusal is returned too.
    pub fn submit_in(&self, lane: Lane, job: Job) -> Result<(), Refusal> {
        let c = &self.shared.counters;
        let refuse = |job: Job, refusal: Refusal| {
            job.reply.send(Response::Refused(refusal.clone()));
            Err(refusal)
        };
        if self.shared.stopped.load(Ordering::Acquire) || self.fatal().is_some() {
            Counters::bump(&c.stopped);
            return refuse(job, stopped());
        }
        // The clock is read only while timing is on.
        let since = self.shared.timings.on().then(Instant::now);
        let pushed = {
            let mut w = lock(&self.shared.waiting);
            if w.stop {
                Err((job, stopped()))
            } else {
                match w.queue.push(lane, job, since) {
                    None => Ok(()),
                    Some(job) => Err((
                        job,
                        Refusal::new(ErrorCode::Overloaded, "executor queue is full"),
                    )),
                }
            }
        };
        match pushed {
            Ok(()) => {
                self.shared.wake.notify_one();
                Ok(())
            }
            Err((job, refusal)) => {
                let counter = if refusal.code == ErrorCode::Overloaded {
                    &c.queue_full
                } else {
                    &c.stopped
                };
                Counters::bump(counter);
                refuse(job, refusal)
            }
        }
    }

    /// Close every generation of the binding with `nonce`. Never refused by
    /// load or deadlines: applied before the executor selects its next job.
    /// Refused only if the executor has stopped or the fence lane overflows.
    pub fn close(&self, nonce: ConnectionNonce) -> Result<(), Refusal> {
        self.fence(Fence::Connection(nonce))
    }

    /// Close the binding of `at` if that generation is still current, on the
    /// same never-refused lane as [`Handle::close`]. For a view repair the
    /// adapter never acknowledged.
    pub fn close_session(&self, at: super::At) -> Result<(), Refusal> {
        self.fence(Fence::Session(at))
    }

    fn fence(&self, fence: Fence) -> Result<(), Refusal> {
        if self.shared.stopped.load(Ordering::Acquire) {
            return Err(stopped());
        }
        {
            let mut w = lock(&self.shared.waiting);
            if w.fences.len() >= MAX_PENDING_CLOSES {
                return Err(Refusal::new(ErrorCode::Unavailable, "close lane is full"));
            }
            w.fences.push_back(fence);
        }
        self.shared.wake.notify_one();
        Ok(())
    }

    /// The fault that stopped the executor, if any.
    pub fn fatal(&self) -> Option<Fault> {
        lock(&self.shared.fatal).clone()
    }

    /// Counters and queue depths for diagnostics.
    pub fn stats(&self) -> Stats {
        let lens = lock(&self.shared.waiting).queue.lens();
        Stats::read(&self.shared.counters, lens)
    }

    /// Turn per-command queue and work timing on or off (`crate::timing`).
    /// Off by default; jobs admitted while it was off have no queue wait.
    pub fn set_timing(&self, on: bool) {
        self.shared.timings.set(on);
    }

    /// The timing tables so far.
    pub fn timing(&self) -> Report {
        self.shared.timings.report()
    }
}

fn stopped() -> Refusal {
    Refusal::new(ErrorCode::Unavailable, "executor is stopped")
}

pub(super) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the thread does next.
enum Next {
    /// Make the open group durable and answer it, then ask again.
    Flush,
    Fences(Vec<Fence>),
    /// The next job, and whether another waits behind it. Boxed: a job
    /// carries its command and reply sinks.
    Job(Box<Queued>, bool),
    Stop,
}

/// Marks the executor stopped, and fatal if the thread is unwinding, however
/// `run` ends. Jobs still queued answer `UNAVAILABLE` through their replies.
struct StopGuard(Arc<Shared>);

impl Drop for StopGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let mut fatal = lock(&self.0.fatal);
            if fatal.is_none() {
                *fatal = Some(Fault::Executor("executor thread panicked".into()));
            }
        }
        self.0.stopped.store(true, Ordering::Release);
        let leftover: Vec<Job> = {
            let mut w = lock(&self.0.waiting);
            std::iter::from_fn(|| w.queue.pop().map(|q| q.job)).collect()
        };
        for job in leftover {
            Counters::bump(&self.0.counters.stopped);
            job.reply.send(Response::Refused(stopped()));
        }
    }
}

impl<S: Storage> Worker<S> {
    fn next(&self) -> Next {
        let mut w = lock(&self.shared.waiting);
        // Never wait, close a session or stop with answers held back.
        if self.hold.is_some() && (!w.fences.is_empty() || w.queue.lens() == (0, 0)) {
            return Next::Flush;
        }
        loop {
            if !w.fences.is_empty() {
                return Next::Fences(w.fences.drain(..).collect());
            }
            if let Some(job) = w.queue.pop() {
                let more = w.queue.lens() != (0, 0);
                return Next::Job(Box::new(job), more);
            }
            if w.stop {
                return Next::Stop;
            }
            w = self.shared.wake.wait(w).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub(super) fn run(mut self) {
        let _guard = StopGuard(self.shared.clone());
        loop {
            let (job, since, more) = match self.next() {
                Next::Flush => {
                    self.close_group();
                    continue;
                }
                // Fences first: they close work for their connections.
                Next::Fences(fences) => {
                    for fence in fences {
                        Counters::bump(&self.shared.counters.fences);
                        match fence {
                            Fence::Connection(nonce) => self.registry.close(&nonce),
                            Fence::Session(at) => self.registry.close_session(&at),
                        };
                    }
                    // A dropped session stops its character's decay now.
                    self.settle_or_stop(Self::settle_released);
                    continue;
                }
                Next::Job(queued, more) => {
                    let Queued { job, since, .. } = *queued;
                    (job, since, more)
                }
                Next::Stop => {
                    // Sessions still open at a stop: their decay stops with
                    // the core, so downtime never decays.
                    self.settle_or_stop(Self::release_all);
                    break;
                }
            };
            if self.fatal() {
                Counters::bump(&self.shared.counters.stopped);
                job.reply.send(Response::Refused(stopped()));
                continue;
            }
            if job.cancelled.load(Ordering::Acquire) {
                // A retired caller: unwind all of its queued work at once.
                let more = lock(&self.shared.waiting).queue.take_cancelled();
                for job in std::iter::once(job).chain(more) {
                    Counters::bump(&self.shared.counters.cancelled);
                    self.answer_unstarted(
                        job,
                        refused(ErrorCode::Unavailable, "cancelled before it started"),
                    );
                }
                continue;
            }
            if Instant::now() > job.deadline && !job.command.is_settled() {
                Counters::bump(&self.shared.counters.deadline);
                self.answer_unstarted(
                    job,
                    refused(
                        ErrorCode::DeadlineExceeded,
                        "deadline passed before it started",
                    ),
                );
                continue;
            }
            // Writes with more work behind them share one flush. The group
            // ends when nothing waits (`next`), so an idle core never
            // delays an answer.
            if more && self.hold.is_none() && job.command.mutates() {
                self.open_group();
                if self.fatal() {
                    Counters::bump(&self.shared.counters.stopped);
                    job.reply.send(Response::Refused(stopped()));
                    continue;
                }
            }
            Counters::bump(&self.shared.counters.executed);
            self.run_one(job, since);
            if self.fatal() || self.hold.as_ref().is_some_and(Hold::is_full) {
                self.close_group();
            }
        }
        self.shared.stopped.store(true, Ordering::Release);
    }

    /// Execute one admitted job and answer it exactly once. With timing on,
    /// record its queue wait (from `since`) and its work before the answer,
    /// so whoever sees the answer sees the record.
    fn run_one(&mut self, job: Job, since: Option<Instant>) {
        let timed = self
            .shared
            .timings
            .on()
            .then(|| (job.command.label(), Instant::now()));
        let mutates = job.command.mutates();
        let moves_money = job.command.moves_money();
        let mut reply = job.reply;
        // If execution unwinds, a write may have committed: the dropped
        // reply must not claim that nothing happened.
        reply.set_uncertain(mutates);
        self.sink = reply.sink.take();
        let mut events = reply.events.take().map(|e| *e).unwrap_or_default();
        if let Some(hold) = &self.hold {
            self.sink = self.sink.take().map(|s| hold.changes(s));
            events = hold.events(events);
        }
        self.containers = events.containers;
        self.data = events.data;
        self.vehicles = events.vehicles;
        self.money = events.money;
        self.identity = events.identity;
        self.requires = None;
        // A logout, replaced load or close inside the job releases its
        // character's status values before the reply.
        let response = match self
            .ledger_start(moves_money)
            .and_then(|()| self.execute(job.command))
            .and_then(|r| {
                if moves_money {
                    self.publish_ledger()?;
                }
                Ok(r)
            })
            .and_then(|r| self.settle_released().map(|()| r))
        {
            Ok(r) => r,
            Err(fault) => {
                let code = if mutates {
                    fault.code()
                } else {
                    ErrorCode::Unavailable
                };
                *lock(&self.shared.fatal) = Some(fault);
                refused(code, "storage fault; the core is stopping")
            }
        };
        self.sink = None;
        self.containers = None;
        self.data = None;
        self.vehicles = None;
        self.money = None;
        self.identity = None;
        // A refusal carries no requirement, even after a commit fault.
        let requires = self
            .requires
            .take()
            .filter(|_| !matches!(response, Response::Refused(_)));
        if let Some((label, start)) = timed {
            let queue = since.map(|t| start.saturating_duration_since(t));
            self.shared.timings.job(label, queue, start.elapsed());
        }
        match &mut self.hold {
            Some(hold) => hold.answer(reply, response, requires, mutates),
            None => reply.finish(response, requires),
        }
    }

    /// Answer a job that did not run, behind the answers of an open group.
    fn answer_unstarted(&mut self, job: Job, response: Response) {
        match &mut self.hold {
            Some(hold) => hold.answer(job.reply, response, None, false),
            None => job.reply.send(response),
        }
    }

    /// Start holding replies and events until [`Worker::close_group`], if
    /// the storage groups commits.
    fn open_group(&mut self) {
        match self.storage.group_begin() {
            Ok(true) => self.hold = Some(Hold::new()),
            Ok(false) => {}
            Err(fault) => *lock(&self.shared.fatal) = Some(fault),
        }
    }

    /// Flush the open group, then send what it held. A failed flush leaves
    /// every write of the group unknown and stops the executor.
    fn close_group(&mut self) {
        let Some(hold) = self.hold.take() else {
            return;
        };
        match self.storage.group_end() {
            Ok(()) => hold.release(),
            Err(fault) => {
                // Stopped before anyone hears of it.
                lock(&self.shared.fatal).get_or_insert_with(|| fault.clone());
                hold.fail(&fault);
            }
        }
    }

    /// Before the first job that may post money, note the ledger's head:
    /// what was committed before this process published nothing.
    fn ledger_start(&mut self, moves_money: bool) -> Result<(), Fault> {
        if moves_money && self.ledger_seen.is_none() {
            self.ledger_seen = Some(self.storage.ledger_head()?);
        }
        Ok(())
    }

    pub(super) fn fatal(&self) -> bool {
        lock(&self.shared.fatal).is_some()
    }

    /// Run a status bookkeeping write outside any job. After a fault the
    /// connection is never used again: skip it, and let the next startup
    /// settle what was left selected. A new fault stops the executor.
    fn settle_or_stop(&mut self, write: fn(&mut Self) -> Result<(), Fault>) {
        if self.fatal() {
            self.registry.take_released();
            return;
        }
        if let Err(fault) = write(self) {
            *lock(&self.shared.fatal) = Some(fault);
        }
    }
}
