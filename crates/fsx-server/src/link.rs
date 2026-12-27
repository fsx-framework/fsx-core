// SPDX-License-Identifier: GPL-3.0-only
//! One authenticated adapter link.
//!
//! Reads frames, admits each request against the link's count, byte and
//! outbound limits (`link_admit.rs`), checks the calling resource's
//! registration and grants (`link_frames.rs`), and submits ordered work to
//! the executor in lanes: lifecycle work on the control lane, gameplay per
//! resource and actor. Closes and retirements are never refused, not even
//! while draining. Results return in completion order over a byte-bounded
//! outbound queue; each request's frames were reserved before it was
//! admitted. Silence triggers a ping and then closes the link; a stalled
//! partial frame or a writer that makes no progress closes it; a stop
//! request drains it. When the link ends, every binding made over it is
//! closed and its resource instances are fenced.
//!
//! Each job's view changes and its result return on one ordered channel,
//! so a `changes` frame always precedes the result of the call that caused
//! it. Selection lives in `link_select.rs`, view repair and change batches in
//! `changes.rs`. Pressure and every refusal are reported as `link.pressure`
//! and `link.closed` events.

use crate::calls::response_value;
use crate::config::Config;
use crate::log;
use crate::wire::{self, Out, Req, Violation};
use admit::{Budget, Charge};
use fsx_core::containers::ContainerEvent;
use fsx_core::executor::{
    At, Command, ContainerCommand, Handle, Job, Lane, MoneyCommand, Reply, Response,
};
use fsx_core::money::MoneyEvent;
use fsx_core::outcome::Refusal;
use fsx_core::projection::{Batch, Requires};
use fsx_core::vehicles::VehicleEvent;
use fsx_protocol::{Decoder, json::parse_object};
use fsx_types::{ConnectionNonce, InstanceId, RequestId, ResourceName};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};

/// What the link needs from the server.
#[derive(Debug, Clone)]
pub struct Ctx {
    pub cfg: Arc<Config>,
    pub exec: Handle,
    pub epoch: String,
    /// The open operation era, sent in `welcome`.
    pub era: String,
    /// True once the server is stopping.
    pub stop: watch::Receiver<bool>,
}

/// Why the link ended.
#[derive(Debug, PartialEq, Eq)]
pub enum End {
    Peer,
    Violation(String),
    Idle,
    PartialFrame,
    OutboundFull,
    OutboundStalled,
    Drained,
    DrainDeadline,
}

impl End {
    /// A fixed code for diagnostics; never peer-supplied text.
    pub fn code(&self) -> &'static str {
        match self {
            End::Peer => "peer_closed",
            End::Violation(_) => "protocol_violation",
            End::Idle => "idle_timeout",
            End::PartialFrame => "partial_frame_timeout",
            End::OutboundFull => "outbound_limit",
            End::OutboundStalled => "outbound_stalled",
            End::Drained => "drained",
            End::DrainDeadline => "drain_deadline",
        }
    }
}

/// What the executor returns on a link's one ordered path.
enum Event {
    /// A job's change batch, ahead of its result.
    Changes(RequestId, Batch),
    /// A job's changed stashes and drops, ahead of its result; `None` for
    /// the drop timer's own job, which answers no request.
    Containers(Option<RequestId>, Vec<ContainerEvent>),
    /// A job's committed `character.data` events, ahead of its result.
    Data(RequestId, Vec<fsx_core::identity::DataEvent>),
    /// A job's changed vehicles (`vehicle.changed`), ahead of its result.
    Vehicles(RequestId, Vec<VehicleEvent>),
    /// The drop timer's job finished.
    Expired,
    /// A job's `money` events, ahead of its result; `None` for the payroll
    /// timer's own job.
    Money(Option<RequestId>, Vec<MoneyEvent>),
    /// A job's `identity` events, ahead of its result.
    Identity(RequestId, Vec<fsx_core::admin::IdentityEvent>),
    /// The payroll timer's view changes, unreserved like its events.
    TimerChanges(Batch),
    /// The payroll timer's job finished.
    Paid,
    /// A job's result and the revision its caller must see installed.
    Done(RequestId, Response, Option<Requires>),
}

struct Instance {
    id: InstanceId,
    grants: HashSet<String>,
    cancelled: Arc<AtomicBool>,
}

/// One admitted request, from admission to its last frame.
struct Flight {
    resource: Option<ResourceName>,
    /// For a bind: its nonce, kept for teardown only if the bind succeeds.
    nonce: Option<ConnectionNonce>,
    charge: Charge,
}

/// Nonces a link may track at once: live bindings plus binds in flight.
pub const MAX_LINK_NONCES: usize = 4_096;
/// Time the writer gets to flush after the link ends before it is aborted.
const WRITER_GRACE: Duration = Duration::from_millis(500);
/// Least time between two `link.pressure` events.
const PRESSURE_EVERY: Duration = Duration::from_secs(10);
/// How often the drop timer asks the executor to close due drops.
const EXPIRE_EVERY: Duration = Duration::from_secs(1);
/// How often the payroll timer asks the executor to run the current
/// interval's payroll, which runs at most once.
const PAYROLL_EVERY: Duration = Duration::from_secs(2);

struct Link {
    ctx: Ctx,
    out: Out,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    queued: Arc<AtomicUsize>,
    max_frame: usize,
    results: mpsc::UnboundedSender<Event>,
    instances: HashMap<ResourceName, Instance>,
    flights: HashMap<u64, Flight>,
    budget: Budget,
    /// Checked calls waiting for capacity.
    waiting: wait::Line,
    last_request: u64,
    nonces: HashSet<ConnectionNonce>,
    draining: bool,
    /// Loading selections by sync ID (the select request's ID).
    selects: HashMap<String, Pending>,
    /// `installed` request ID -> sync ID of the selection it activates.
    activations: HashMap<u64, String>,
    /// View repairs by sync ID, from request to `installed`.
    repairs: HashMap<String, changes::Repair>,
    /// The drop timer: when it last asked the executor, and whether that
    /// job is still running.
    expiry: (Option<Instant>, bool),
    /// Audited calls in flight and operations already audited, when the
    /// adapter accepts `audit` frames (`crate::audit`).
    audit: Option<crate::audit::Log>,
    /// The adapter accepts `money.changed` events; without it they are left
    /// out of its `money` frames.
    money_changes: bool,
    /// The payroll timer, like the drop timer.
    payroll: (Option<Instant>, bool),
}

/// A selection whose snapshot is out and whose result waits for `installed`.
struct Pending {
    request: RequestId,
    at: At,
    deadline: Instant,
    /// The resource that asked; retiring it abandons the load.
    owner: Option<ResourceName>,
}

impl Link {
    fn queued(&self) -> usize {
        self.queued.load(Ordering::Acquire)
    }

    fn encode(&self, frame: &serde_json::Value) -> Result<Vec<u8>, End> {
        fsx_protocol::encode(frame.to_string().as_bytes(), self.max_frame)
            .map_err(|_| End::Violation("outbound frame exceeds the negotiated limit".into()))
    }

    fn enqueue(&self, encoded: Vec<u8>) -> Result<(), End> {
        self.queued.fetch_add(encoded.len(), Ordering::AcqRel);
        self.tx.send(encoded).map_err(|_| End::Peer)
    }

    /// Queue one unreserved frame (pong, ping, draining or an answer given
    /// before admission). Ends the link past the outbound byte limit.
    fn send(&self, frame: serde_json::Value) -> Result<(), End> {
        let encoded = self.encode(&frame)?;
        if !self.budget.fits(self.queued(), encoded.len()) {
            return Err(End::OutboundFull);
        }
        self.enqueue(encoded)
    }

    /// Queue one frame of request `id`, paid from its reservation.
    fn send_for(&mut self, id: &RequestId, frame: serde_json::Value) -> Result<(), End> {
        let encoded = self.encode(&frame)?;
        let queued = self.queued();
        let fits = match self.flights.get_mut(&id.get()) {
            Some(f) => self.budget.spend(&mut f.charge, encoded.len(), queued),
            None => self.budget.fits(queued, encoded.len()),
        };
        if !fits {
            return Err(End::OutboundFull);
        }
        self.enqueue(encoded)
    }

    fn reply_now(&self, req: &Req, r: Result<serde_json::Value, Refusal>) -> Result<(), End> {
        match r {
            Ok(v) => self.send(self.out.value(&req.id, v)),
            Err(e) => self.send(self.out.error(&req.id, &e)),
        }
    }

    /// Answer a request refused at admission, and report it.
    fn reject(
        &self,
        req: &Req,
        refusal: Refusal,
        resource: Option<&ResourceName>,
    ) -> Result<(), End> {
        self.reject_after(req, refusal, resource, None)
    }

    /// [`Link::reject`] with the wait a rate refusal asks for, sent as
    /// `retryAfterMs`.
    fn reject_after(
        &self,
        req: &Req,
        refusal: Refusal,
        resource: Option<&ResourceName>,
        after: Option<Duration>,
    ) -> Result<(), End> {
        let after_ms = after.map(|d| {
            let ms = u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
            ms.clamp(1, u64::from(fsx_types::MAX_WIRE_INT))
        });
        let mut fields = json!({"code": refusal.code.as_str(), "reason": refusal.message,
                                "resource": resource.map(ResourceName::as_str)});
        let mut frame = self.out.error(&req.id, &refusal);
        if let Some(ms) = after_ms {
            fields["retryAfterMs"] = ms.into();
            frame["error"]["retryAfterMs"] = ms.into();
        }
        log::limited("request.rejected", fields);
        self.send(frame)
    }

    /// Submit admitted work to the executor in `lane`, with the request's
    /// budget clamped by config.
    fn submit(
        &mut self,
        req: &Req,
        command: Command,
        lane: Lane,
        cancelled: Arc<AtomicBool>,
        flight: Flight,
    ) -> Result<(), End> {
        let budget = u64::from(req.budget_ms).min(self.ctx.cfg.limits.call_ms);
        let deadline = Instant::now() + Duration::from_millis(budget);
        self.submit_by(req, command, lane, cancelled, flight, deadline)
    }

    /// [`Link::submit`] with the latest start already known: a call's
    /// budget runs from its arrival, waiting included.
    fn submit_by(
        &mut self,
        req: &Req,
        command: Command,
        lane: Lane,
        cancelled: Arc<AtomicBool>,
        flight: Flight,
        deadline: Instant,
    ) -> Result<(), End> {
        let (changes, results) = (self.results.clone(), self.results.clone());
        let containers = self.results.clone();
        let data = self.results.clone();
        let vehicles = self.results.clone();
        let money = self.results.clone();
        let identity = self.results.clone();
        let id = req.id;
        let job = Job {
            command,
            deadline,
            cancelled,
            reply: Reply::ordered(
                move |batch| changes.send(Event::Changes(id, batch)).is_ok(),
                move |r, requires| {
                    let _ = results.send(Event::Done(id, r, requires));
                },
            )
            .with_containers(move |events| {
                containers.send(Event::Containers(Some(id), events)).is_ok()
            })
            .with_data(move |events| data.send(Event::Data(id, events)).is_ok())
            .with_vehicles(move |events| vehicles.send(Event::Vehicles(id, events)).is_ok())
            .with_money(move |events| money.send(Event::Money(Some(id), events)).is_ok())
            .with_identity(move |events| identity.send(Event::Identity(id, events)).is_ok()),
        };
        self.flights.insert(req.id.get(), flight);
        // A refused submit has already called the reply, which queues the
        // refusal like any other result; capacity is released there.
        let _ = self.ctx.exec.submit_in(lane, job);
        Ok(())
    }

    /// The drop timer: at most once a second, and never twice at once, ask
    /// the executor to close due drops in executor order. Its `containers`
    /// frame is unreserved, like a ping; a frame that does not fit ends the
    /// link. Commands that touch a drop close it first if it is due, so a
    /// link that is down misses nothing.
    fn expire_drops(&mut self, now: Instant) {
        let (last, running) = self.expiry;
        if running
            || self.draining
            || !self.ctx.cfg.modules.iter().any(|m| m == "inventory")
            || last.is_some_and(|t| now.duration_since(t) < EXPIRE_EVERY)
        {
            return;
        }
        self.expiry = (Some(now), true);
        let (events, done) = (self.results.clone(), self.results.clone());
        let job = Job {
            command: ContainerCommand::Expire.into(),
            deadline: now + EXPIRE_EVERY,
            cancelled: frames::fresh(),
            reply: Reply::ordered(
                |_| true,
                move |_, _| {
                    let _ = done.send(Event::Expired);
                },
            )
            .with_containers(move |closed| events.send(Event::Containers(None, closed)).is_ok()),
        };
        // A refused job has already answered through its reply.
        let _ = self.ctx.exec.submit_in(Lane::Control, job);
    }

    /// The payroll timer: at most every two seconds, and never twice at once,
    /// ask the executor to run the current interval's payroll in executor
    /// order; it runs at most once per interval. Its change batches and
    /// `money` frames are unreserved, like a ping.
    fn run_payroll(&mut self, now: Instant) {
        let (last, running) = self.payroll;
        if running
            || self.draining
            || self.ctx.cfg.money.money.payroll.is_none()
            || !self.ctx.cfg.modules.iter().any(|m| m == "economy")
            || last.is_some_and(|t| now.duration_since(t) < PAYROLL_EVERY)
        {
            return;
        }
        self.payroll = (Some(now), true);
        let (batches, events, done) = (
            self.results.clone(),
            self.results.clone(),
            self.results.clone(),
        );
        let job = Job {
            command: MoneyCommand::Payroll.into(),
            deadline: now + PAYROLL_EVERY,
            cancelled: frames::fresh(),
            reply: Reply::ordered(
                move |batch| batches.send(Event::TimerChanges(batch)).is_ok(),
                move |_, _| {
                    let _ = done.send(Event::Paid);
                },
            )
            .with_money(move |paid| events.send(Event::Money(None, paid)).is_ok()),
        };
        // A refused job has already answered through its reply.
        let _ = self.ctx.exec.submit_in(Lane::Control, job);
    }

    /// Queue one `money` frame, from request `id`'s reservation or, for the
    /// payroll timer, unreserved.
    fn money(&mut self, id: Option<&RequestId>, events: &[MoneyEvent]) -> Result<(), End> {
        let kept: Vec<MoneyEvent>;
        let events = if self.money_changes {
            events
        } else {
            kept = events
                .iter()
                .filter(|e| !matches!(e, MoneyEvent::Changed(_)))
                .cloned()
                .collect();
            &kept
        };
        if events.is_empty() {
            return Ok(());
        }
        let frame = self.out.money(events);
        match id {
            Some(id) => self.send_for(id, frame),
            None => self.send(frame),
        }
    }

    /// Queue one `containers` frame, from request `id`'s reservation or,
    /// for the drop timer, unreserved.
    fn containers(&mut self, id: Option<&RequestId>, events: &[ContainerEvent]) -> Result<(), End> {
        if events.is_empty() {
            return Ok(());
        }
        let frame = self.out.containers(events);
        match id {
            Some(id) => self.send_for(id, frame),
            None => self.send(frame),
        }
    }

    /// Queue one `data` frame, paid from request `id`'s reservation.
    fn data(
        &mut self,
        id: &RequestId,
        events: &[fsx_core::identity::DataEvent],
    ) -> Result<(), End> {
        if events.is_empty() {
            return Ok(());
        }
        let frame = self.out.data(events);
        self.send_for(id, frame)
    }

    /// Queue one `identity` frame from request `id`'s reservation.
    fn identity(
        &mut self,
        id: &RequestId,
        events: &[fsx_core::admin::IdentityEvent],
    ) -> Result<(), End> {
        if events.is_empty() {
            return Ok(());
        }
        let frame = self.out.identity(events);
        self.send_for(id, frame)
    }

    /// Queue one `vehicles` frame from request `id`'s reservation.
    fn vehicles(&mut self, id: &RequestId, events: &[VehicleEvent]) -> Result<(), End> {
        if events.is_empty() {
            return Ok(());
        }
        let frame = self.out.vehicles(events);
        self.send_for(id, frame)
    }

    /// Release a request's capacity once its last frame is queued. A bind
    /// that did not bind forgets its nonce.
    fn release(&mut self, id: &RequestId, bound: bool) {
        if let Some(f) = self.flights.remove(&id.get()) {
            if let Some(nonce) = &f.nonce
                && !bound
            {
                self.nonces.remove(nonce);
            }
            self.budget.release(f.charge);
        }
    }

    /// Route one executor response to the wire.
    fn result(
        &mut self,
        id: RequestId,
        response: Response,
        requires: Option<Requires>,
    ) -> Result<(), End> {
        // A select's snapshot goes out first; its result waits for installed.
        if let Response::Snapshot {
            session,
            generation,
            view,
            is_new,
        } = response
        {
            return self.select_snapshot(id, session, generation, view, is_new);
        }
        if self.activations.contains_key(&id.get()) {
            return self.activated(id, response);
        }
        if let Some(sync) = self.repair_of(&id) {
            return self.repair_result(id, &sync, response);
        }
        let bound = matches!(response, Response::Bound { .. });
        let audited = self.audit.as_mut().and_then(|log| {
            let receipt = match &response {
                Response::Receipt(r) => Some(r),
                _ => None,
            };
            log.take(id.get(), receipt)
        });
        let frame = match response_value(response) {
            Ok(v) => self.out.value_requiring(&id, v, requires.as_ref()),
            Err(e) => self.out.error(&id, &e),
        };
        self.send_for(&id, frame)?;
        if let Some(entry) = audited {
            self.send_audit(&id, &entry)?;
        }
        self.release(&id, bound);
        Ok(())
    }

    /// Queue an `audit` frame after its call's result, from what is left
    /// of the call's reservation. Best effort: a frame that does not fit
    /// the outbound budget is dropped and reported, and the link stays.
    fn send_audit(&mut self, id: &RequestId, entry: &crate::audit::Entry) -> Result<(), End> {
        let frame = self.out.audit(entry);
        let Ok(encoded) = self.encode(&frame) else {
            log::limited("audit.dropped", json!({"reason": "frame too large"}));
            return Ok(());
        };
        let queued = self.queued();
        let fits = match self.flights.get_mut(&id.get()) {
            Some(f) => self.budget.spend(&mut f.charge, encoded.len(), queued),
            None => self.budget.fits(queued, encoded.len()),
        };
        if !fits {
            log::limited("audit.dropped", json!({"reason": "outbound budget"}));
            return Ok(());
        }
        self.enqueue(encoded)
    }

    /// Answer request `id` from its reservation, then release it.
    fn finish(&mut self, id: &RequestId, r: Result<serde_json::Value, Refusal>) -> Result<(), End> {
        let frame = match r {
            Ok(v) => self.out.value(id, v),
            Err(e) => self.out.error(id, &e),
        };
        let sent = self.send_for(id, frame);
        self.release(id, false);
        sent
    }

    fn in_flight(&self) -> usize {
        self.flights.len()
    }

    /// Counters and gauges for `link.pressure` and `link.closed`.
    fn pressure(&self) -> serde_json::Value {
        let e = self.ctx.exec.stats();
        let mut fields = json!({
            "rejected": self.budget.rejected.to_json(),
            "overReservation": self.budget.over_reservation,
            "waited": self.waiting.waited,
            "waiting": self.waiting.len(),
            "gauges": self.budget.gauges(self.queued()),
            "executor": {
                "queueFull": e.queue_full, "deadline": e.deadline, "cancelled": e.cancelled,
                "stopped": e.stopped, "fences": e.fences, "executed": e.executed,
                "queuedControl": e.queued_control, "queuedBusiness": e.queued_business,
            },
        });
        let timing = self.ctx.exec.timing();
        if timing.enabled {
            fields["executorTiming"] = timing_json(&timing);
        }
        fields
    }

    /// Fence everything this link created.
    fn teardown(&mut self) {
        for (_, inst) in self.instances.drain() {
            inst.cancelled.store(true, Ordering::Release);
        }
        let nonces: Vec<ConnectionNonce> = self.nonces.drain().collect();
        let failed = nonces
            .into_iter()
            .filter(|nonce| self.ctx.exec.close(nonce.clone()).is_err())
            .count();
        if failed > 0 {
            log::event("link.teardown_closes_failed", json!({"count": failed}));
        }
    }
}

/// The optional frames an adapter asked for in its hello.
#[derive(Clone, Copy, Debug, Default)]
pub struct Accepts {
    pub audit: bool,
    pub money_changes: bool,
}

/// Serve one link until it ends. `pending` holds bytes already read after
/// the hello frame.
pub async fn run<S>(
    stream: S,
    mut ctx: Ctx,
    link_id: String,
    max_frame: usize,
    mut decoder: Decoder,
    pending: Vec<Vec<u8>>,
    accepts: Accepts,
) -> End
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let queued = Arc::new(AtomicUsize::new(0));
    let written = Arc::new(AtomicU64::new(0));
    let (writer_queued, writer_written) = (queued.clone(), written.clone());
    let writer_task = tokio::spawn(async move {
        while let Some(bytes) = rx.recv().await {
            let n = bytes.len();
            if writer.write_all(&bytes).await.is_err() {
                break;
            }
            writer_queued.fetch_sub(n, Ordering::AcqRel);
            writer_written.fetch_add(n as u64, Ordering::AcqRel);
        }
        let _ = writer.shutdown().await;
    });
    let (results_tx, mut results) = mpsc::unbounded_channel();
    let out = Out {
        epoch: ctx.epoch.clone(),
        link: link_id.clone(),
    };
    let limits = ctx.cfg.limits;
    let mut link = Link {
        ctx: ctx.clone(),
        out,
        tx,
        queued,
        max_frame,
        results: results_tx,
        instances: HashMap::new(),
        flights: HashMap::new(),
        budget: Budget::new(&limits, max_frame),
        waiting: wait::Line::new(limits.waiting as usize, limits.per_actor as usize),
        last_request: 0,
        nonces: HashSet::new(),
        draining: false,
        selects: HashMap::new(),
        activations: HashMap::new(),
        repairs: HashMap::new(),
        expiry: (None, false),
        audit: accepts.audit.then(crate::audit::Log::default),
        money_changes: accepts.money_changes,
        payroll: (None, false),
    };
    let ping_every = Duration::from_millis(limits.ping_ms);
    let idle_after = Duration::from_millis(limits.idle_ms);
    let frame_within = Duration::from_millis(limits.frame_ms);
    let mut last_inbound = Instant::now();
    let mut last_ping = Instant::now();
    let mut frame_started: Option<Instant> = None;
    let mut ping_n: u64 = 0;
    let mut drain_deadline: Option<Instant> = None;
    // The writer must make progress on a nonempty backlog within the frame
    // limit, or the adapter has stopped reading.
    let (mut last_written, mut last_progress) = (0u64, Instant::now());
    let (mut reported, mut last_report) = ((0u64, 0u64), Instant::now());
    // One interval for every timer, so a chatty peer cannot postpone the
    // partial-frame, idle or drain checks.
    let tick = Duration::from_millis(limits.ping_ms.min(limits.frame_ms).clamp(10, 250));
    let mut ticker = tokio::time::interval(tick);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut buf = vec![0u8; 16 * 1024];
    let mut frames: Vec<Vec<u8>> = pending;

    let end = 'outer: loop {
        for payload in frames.drain(..) {
            let parsed = parse_object(&payload, fsx_protocol::WIRE)
                .map_err(|e| Violation(format!("frame is not strict JSON: {e}")))
                .and_then(|obj| wire::parse_link(&obj, &ctx.epoch, &link_id));
            let result = match parsed {
                Ok(frame) => link.handle(frame, payload.len()),
                Err(v) => Err(End::Violation(v.0)),
            };
            if let Err(end) = result {
                break 'outer end;
            }
        }
        if let Err(end) = link.start_waiting() {
            break end;
        }
        if link.draining && link.in_flight() == 0 {
            break End::Drained;
        }
        tokio::select! {
            read = reader.read(&mut buf) => match read {
                Ok(0) | Err(_) => break End::Peer,
                Ok(n) => {
                    last_inbound = Instant::now();
                    let was_mid = decoder.mid_frame();
                    if let Err(e) = decoder.push(&buf[..n], &mut frames) {
                        break End::Violation(format!("framing: {}", e.code()));
                    }
                    frame_started = match (decoder.mid_frame(), was_mid && frames.is_empty()) {
                        (true, true) => frame_started,
                        (true, false) => Some(Instant::now()),
                        (false, _) => None,
                    };
                }
            },
            Some(event) = results.recv() => {
                let sent = match event {
                    Event::Changes(id, batch) => link.changes(&id, &batch),
                    Event::Containers(id, events) => link.containers(id.as_ref(), &events),
                    Event::Data(id, events) => link.data(&id, &events),
                    Event::Vehicles(id, events) => link.vehicles(&id, &events),
                    Event::Identity(id, events) => link.identity(&id, &events),
                    Event::Expired => {
                        link.expiry.1 = false;
                        Ok(())
                    }
                    Event::Money(id, events) => link.money(id.as_ref(), &events),
                    Event::TimerChanges(batch) => {
                        if batch.is_empty() {
                            Ok(())
                        } else {
                            link.send(link.out.changes(&batch))
                        }
                    }
                    Event::Paid => {
                        link.payroll.1 = false;
                        Ok(())
                    }
                    Event::Done(id, response, requires) => link.result(id, response, requires),
                };
                if let Err(end) = sent {
                    break end;
                }
            },
            changed = ctx.stop.changed(), if !link.draining => {
                if changed.is_err() || *ctx.stop.borrow() {
                    link.draining = true;
                    link.abandon_all();
                    if let Err(end) = link.refuse_waiting() {
                        break end;
                    }
                    drain_deadline = Some(Instant::now() + Duration::from_millis(limits.drain_ms));
                    if let Err(end) = link.send(link.out.draining(limits.drain_ms, "stop")) {
                        break end;
                    }
                }
            },
            _ = ticker.tick() => {
                let now = Instant::now();
                let w = written.load(Ordering::Acquire);
                let blocked = link.queued() > 0 && w == last_written;
                if !blocked {
                    (last_written, last_progress) = (w, now);
                }
                if blocked && now.duration_since(last_progress) > frame_within {
                    break End::OutboundStalled;
                }
                // A peer that stops reading also stalls our reads on the
                // shared TLS stream: name the cause, not the symptom.
                if frame_started.is_some_and(|t| now.duration_since(t) > frame_within) {
                    break if blocked { End::OutboundStalled } else { End::PartialFrame };
                }
                if now.duration_since(last_inbound) > idle_after {
                    break if blocked { End::OutboundStalled } else { End::Idle };
                }
                if now.duration_since(last_inbound) > ping_every && now.duration_since(last_ping) > ping_every {
                    ping_n += 1;
                    last_ping = now;
                    if let Err(end) = link.send(link.out.ping(&format!("p{ping_n}"))) {
                        break end;
                    }
                }
                if drain_deadline.is_some_and(|d| now > d) {
                    break End::DrainDeadline;
                }
                link.expire_loads(now);
                link.expire_repairs(now);
                link.expire_drops(now);
                link.run_payroll(now);
                link.budget.prune_rates(now);
                let seen = (link.budget.rejected.total(), link.budget.over_reservation);
                if seen != reported && now.duration_since(last_report) >= PRESSURE_EVERY {
                    (reported, last_report) = (seen, now);
                    let mut fields = link.pressure();
                    fields["linkId"] = link_id.clone().into();
                    log::event("link.pressure", fields);
                }
            },
        }
    };
    link.teardown();
    let mut fields = link.pressure();
    fields["linkId"] = link_id.clone().into();
    fields["reason"] = end.code().into();
    fields["inFlight"] = link.in_flight().into();
    log::limited("link.closed", fields);
    drop(link);
    // A peer that stopped reading must not hold the link open: give the
    // writer a short grace, then abort it, which closes the socket.
    let mut writer_task = writer_task;
    if tokio::time::timeout(WRITER_GRACE, &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
    }
    end
}

#[path = "link_admit.rs"]
mod admit;
#[path = "changes.rs"]
mod changes;
#[path = "link_decided.rs"]
pub mod decided;
#[path = "link_frames.rs"]
mod frames;
#[path = "link_rate.rs"]
mod rate;
#[path = "link_select.rs"]
mod select;
#[path = "link_wait.rs"]
mod wait;

/// FSX_TIMING's summary: per command label, jobs and the mean and longest
/// queue wait and work in microseconds, and the view refresh totals. Labels
/// are static command names; nothing identifies a player.
fn timing_json(t: &fsx_core::timing::Report) -> serde_json::Value {
    let us = |ns: u64| ns / 1000;
    let commands: serde_json::Map<String, serde_json::Value> = t
        .commands
        .iter()
        .map(|(label, c)| {
            (
                (*label).to_owned(),
                json!({
                    "jobs": c.work.count,
                    "queueMeanUs": us(c.queue.mean_ns()), "queueMaxUs": us(c.queue.max_ns),
                    "workMeanUs": us(c.work.mean_ns()), "workMaxUs": us(c.work.max_ns),
                }),
            )
        })
        .collect();
    let p = &t.projection;
    json!({
        "commands": commands,
        "refresh": {
            "views": p.views, "fieldsRead": p.fields_read, "updates": p.updates,
            "meanUs": us(p.refresh.mean_ns()), "maxUs": us(p.refresh.max_ns),
        },
    })
}
