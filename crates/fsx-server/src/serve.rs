// SPDX-License-Identifier: GPL-3.0-only
//! `fsx-server serve`.
//!
//! Starting: validated config, credentials, exclusive world ownership, a
//! verified schema and identity, every module's definitions compared with
//! the stored ones and the port claimed, all before the first write; then
//! the definitions are seeded and the executor starts. Listening: one TLS
//! listener on loopback; handshakes are bounded and the oldest pending one
//! is evicted when all slots are taken. Active: exactly one adapter link;
//! a second adapter is refused until the first closes. Draining: on the
//! first stop request the link stops admitting, in-flight work settles
//! within the drain budget, the executor answers what is queued, and the
//! process exits 0. A second stop request exits 1 at once.

use crate::config::Config;
use crate::link::{self, Ctx};
use crate::{ids, log, renewal, tls, wire};
use fsx_core::executor::Executor;
use fsx_protocol::{Decoder, MAX_FRAME, encode, json::parse_object};
use fsx_storage::reserve::Reserve;
use fsx_storage::{Access, SqliteStorage, WorldLock};
use fsx_types::ErrorCode;
use serde_json::json;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

/// The bound for every fixed-shape frame (receipts, scalars, errors,
/// snapshots and change batches). An adapter must also negotiate a frame
/// that holds the largest list result (`frame_floor.rs`), which is larger.
pub const MIN_FRAME: u32 = 4_096;
const REFUSAL_GRACE: Duration = Duration::from_millis(500);
/// Extra time after the drain budget before the process gives up waiting.
const EXIT_SLACK: Duration = Duration::from_secs(2);
const LOCK_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum Failure {
    /// Exit 2: the operator must fix configuration, credentials or storage.
    Config(String),
    /// Exit 1: a runtime failure a supervisor may retry with backoff.
    Runtime(String),
}

struct Shared {
    cfg: Arc<Config>,
    /// Replaced when the credentials are renewed; open links keep theirs.
    acceptor: Mutex<TlsAcceptor>,
    /// Held during a renewal, so that only one runs.
    renewing: Mutex<()>,
    active: Mutex<bool>,
    pending: Mutex<VecDeque<(u64, oneshot::Sender<()>)>>,
}

impl Shared {
    /// Renew the credentials when that is due. New links get the result.
    fn renew(&self) {
        let Ok(_one) = self.renewing.try_lock() else {
            return;
        };
        if !renewal::due(&self.cfg, true) {
            return;
        }
        match renewal::server_config(&self.cfg, true) {
            Ok(tls) => {
                *self.acceptor.lock().unwrap_or_else(|e| e.into_inner()) = TlsAcceptor::from(tls);
            }
            Err(e) => log::event("credentials.unusable", json!({"error": e})),
        }
    }
}

/// Releases the active-adapter slot when the link ends by any path.
struct ActiveSlot(Arc<Shared>);

impl Drop for ActiveSlot {
    fn drop(&mut self) {
        *self.0.active.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
}

fn storage_failure(e: fsx_storage::StorageError) -> Failure {
    match e {
        fsx_storage::StorageError::Refused(m) => Failure::Config(m),
        fsx_storage::StorageError::Failed(m) => Failure::Runtime(m),
    }
}

pub fn run(cfg: Config) -> Result<(), Failure> {
    renewal::preflight(&cfg).map_err(Failure::Config)?;
    let db = cfg.storage.path.clone();
    // A missing data directory or world needs the operator (exit 2, never
    // retried by a supervisor); refuse it before the lock file is created.
    fsx_storage::require_world(&db).map_err(storage_failure)?;
    let lock = WorldLock::acquire_within(&db, LOCK_WAIT).map_err(storage_failure)?;
    let mut conn = fsx_storage::open(&db, Access::ReadWrite).map_err(storage_failure)?;
    let info = fsx_storage::identify(&conn, &cfg.world).map_err(storage_failure)?;
    if let Some(e) = &cfg.economy {
        fsx_storage::economy::check_currency(&conn, e.currency).map_err(storage_failure)?;
    }
    // Every refusal below this point comes before the first write. Compare
    // all module definitions read-only, then claim the port, so a refused
    // module or a busy port leaves the world as it was.
    crate::preflight(&cfg, &conn).map_err(storage_failure)?;
    let port = std::net::TcpListener::bind(cfg.adapter.listen)
        .and_then(|l| l.set_nonblocking(true).map(|()| l))
        .map_err(|e| Failure::Runtime(format!("listen {}: {e}", cfg.adapter.listen)))?;
    let server_tls = renewal::server_config(&cfg, false).map_err(Failure::Config)?;
    // Seed or confirm group definitions before admitting any work; a change
    // that would drop members refuses startup with its reason.
    crate::groups_admin::seed(&cfg, &mut conn).map_err(storage_failure)?;
    // Seed or verify item definitions before any work: a definition change
    // that needs a migration refuses startup.
    let now = fsx_core::executor::Clock::now(&ids::SystemClock);
    crate::inventory::sync(&cfg, &mut conn, now).map_err(storage_failure)?;
    // Then merchants and offers: a changed offer version or merchant limit
    // refuses startup. Neither sync issues currency or refills stock.
    crate::shop::sync(&cfg, &mut conn, now).map_err(storage_failure)?;
    // Statuses: settle values a stopped core left decaying, as derived
    // now (after a crash, startup time), then seed the definitions.
    let now_ms = fsx_core::executor::Clock::now_ms(&ids::SystemClock);
    crate::needs::sync(&cfg, &mut conn, now_ms).map_err(storage_failure)?;
    // Account kinds: record the default and assign it to wallets from
    // before kinds, once.
    crate::money_ext::sync(&cfg, &mut conn, now).map_err(storage_failure)?;
    // Playtime: settle any character left selected by an unclean stop.
    let last_alive_ms = crate::status::crash_playtime_end(&db, now_ms);
    fsx_storage::identity_ext::settle_playtime(&mut conn, last_alive_ms)
        .map_err(storage_failure)?;
    let epoch = ids::random_hex128()
        .map_err(|_| Failure::Runtime("secure random source unavailable".into()))?;
    #[allow(unused_mut)]
    let mut storage = SqliteStorage::new(conn)
        .with_modules(fsx_storage::modules::Enabled::from_names(
            cfg.modules.iter().map(String::as_str),
        ))
        .with_identity_extensions(cfg.identity.settings.clone())
        .with_identity_admin(cfg.admin.settings())
        .with_joint(cfg.money.joint_accounts.settings());
    if let Some(settings) = crate::money_ext::settings(&cfg) {
        storage = storage.with_economy(settings);
    }
    if let Some(d) = cfg.inventory.as_ref().and_then(|i| i.drops.as_ref()) {
        storage = storage.with_drops(d.settings);
    }
    if let Some(inv) = &cfg.inventory {
        storage = storage.with_item_uses(inv.uses.clone());
    }
    if let Some(v) = &cfg.vehicles {
        storage = storage.with_vehicles(v.settings.clone());
    }
    // storage.reserve_mib: enforced unless free space cannot be measured
    // at startup.
    let reserve = Reserve::from_mib(&db, cfg.storage.reserve_mib);
    let free = reserve.probe();
    log::event("storage.reserve", reserve_fields(&reserve, &free));
    if free.is_ok() {
        storage.set_reserve(reserve);
    }
    log::event("storage.flush", flush_fields(&db));
    // Drop lifetime: before any call, close every open drop with its recorded
    // removals, or give open drops the configured lifetime.
    drop_startup(&cfg, &mut storage, &info.era)?;
    // Vehicles left out, by `[vehicles] out_on_restart`.
    if let Some(v) = &cfg.vehicles {
        let now_ms = fsx_core::executor::Clock::now_ms(&ids::SystemClock);
        let done = storage
            .restart_vehicles(&info.era, v.out_on_restart, now_ms)
            .map_err(storage_failure)?;
        log::event(
            "vehicles.restart",
            json!({"policy": v.out_on_restart.as_str(), "moved": done.moved.len()}),
        );
    }
    let executor = Executor::start(
        storage,
        info.era.clone(),
        Box::new(ids::RandomIds),
        Box::new(ids::SystemClock),
        cfg.limits.queue as usize,
    )
    .map_err(|e| Failure::Runtime(format!("executor: {e}")))?;
    // Opt-in per-command executor timing, reported with the link's pressure
    // and close events. Off unless FSX_TIMING=1.
    if std::env::var("FSX_TIMING").is_ok_and(|v| v == "1") {
        executor.handle().set_timing(true);
        log::event("executor.timing_enabled", json!({}));
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Failure::Runtime(format!("runtime: {e}")))?;
    let cfg = Arc::new(cfg);
    // `listen` records the run beside the world once it listens; a startup
    // failure before that leaves the last record alone.
    let mut started: Option<i64> = None;
    let result = runtime.block_on(listen(
        cfg.clone(),
        port,
        server_tls,
        &executor,
        epoch.clone(),
        info,
        &mut started,
    ));
    let fatal = executor.handle().fatal();
    let (clean, reason) = match (&result, &fatal) {
        (Ok(reason), None) => (true, *reason),
        (Ok(_), Some(_)) => (false, "executor fault"),
        (Err(_), _) => (false, "drain incomplete"),
    };
    // Recorded while the world lock is still held, so a next owner's
    // `running` record can never be overwritten by this one.
    let record = || {
        if let Some(started) = started {
            let stopped = fsx_core::executor::Clock::now(&ids::SystemClock);
            crate::status::run_stopped(&db, &epoch, started, stopped, clean, reason);
        }
    };
    if result.is_err() {
        record();
        // Work may still hold the executor: keep the world lock and the
        // executor until the process exits instead of waiting on them.
        std::mem::forget(executor);
        std::mem::forget(lock);
    } else {
        // Answer anything still queued, record the stop, then release the
        // world.
        executor.shutdown();
        record();
        drop(lock);
    }
    log::flush_suppressed();
    match (result, fatal) {
        (Err(f), _) => Err(f),
        (Ok(_), Some(fault)) => Err(Failure::Runtime(format!("executor stopped: {fault}"))),
        (Ok(_), None) => Ok(()),
    }
}

async fn listen(
    cfg: Arc<Config>,
    port: std::net::TcpListener,
    server_tls: Arc<rustls::ServerConfig>,
    executor: &Executor,
    epoch: String,
    info: fsx_storage::WorldInfo,
    started: &mut Option<i64>,
) -> Result<&'static str, Failure> {
    let (stop_req_tx, mut stop_req) = tokio::sync::mpsc::channel::<()>(4);
    #[cfg(windows)]
    let _token_file = {
        let prepared = crate::stop::windows::prepare(&cfg).map_err(Failure::Runtime)?;
        tokio::spawn(crate::stop::windows::serve(
            crate::stop::pipe_name(&cfg),
            prepared.token,
            prepared.server,
            stop_req_tx.clone(),
        ));
        prepared.file
    };
    let _keep_sender = stop_req_tx;
    let listener = TcpListener::from_std(port)
        .map_err(|e| Failure::Runtime(format!("listen {}: {e}", cfg.adapter.listen)))?;
    let local = listener
        .local_addr()
        .map_err(|e| Failure::Runtime(format!("listen: {e}")))?;
    let now = fsx_core::executor::Clock::now(&ids::SystemClock);
    crate::status::run_started(&cfg.storage.path, &epoch, now);
    *started = Some(now);
    let shared = Arc::new(Shared {
        cfg: cfg.clone(),
        acceptor: Mutex::new(TlsAcceptor::from(server_tls)),
        renewing: Mutex::new(()),
        active: Mutex::new(false),
        pending: Mutex::new(VecDeque::new()),
    });
    let (stop_tx, stop_rx) = watch::channel(false);
    let ctx = Ctx {
        cfg: cfg.clone(),
        exec: executor.handle(),
        epoch: epoch.clone(),
        era: info.era.as_str().to_owned(),
        stop: stop_rx,
    };
    log::event(
        "listening",
        json!({"listen": local.to_string(), "world": cfg.world.as_str(), "epoch": epoch,
               "era": info.era.as_str(), "schema": info.schema, "configDigest": cfg.digest()}),
    );
    let mut signals = Signals::new();
    let mut links = tokio::task::JoinSet::new();
    let mut serial: u64 = 0;
    let mut fault_check = tokio::time::interval(Duration::from_millis(250));
    let mut renewals = tokio::time::interval_at(
        tokio::time::Instant::now() + renewal::CHECK_EVERY,
        renewal::CHECK_EVERY,
    );
    let mut last_heartbeat = now;
    let mut reserve = ReserveWatch::new(&cfg);
    let reason = loop {
        tokio::select! {
            accepted = listener.accept() => {
                let tcp = match accepted {
                    Ok((tcp, _)) => tcp,
                    Err(e) => {
                        // EMFILE and similar persist; do not spin on them.
                        log::limited("accept.failed", json!({"error": e.kind().to_string()}));
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                serial += 1;
                let (cancel_tx, cancel_rx) = oneshot::channel();
                {
                    let mut pending = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                    if pending.len() as u64 >= cfg.limits.pending_handshakes
                        && let Some((_, oldest)) = pending.pop_front()
                    {
                        let _ = oldest.send(());
                        log::limited("handshake.evicted", json!({}));
                    }
                    pending.push_back((serial, cancel_tx));
                }
                links.spawn(connection(tcp, shared.clone(), ctx.clone(), serial, cancel_rx));
            }
            _ = signals.recv() => break "stop signal",
            Some(()) = stop_req.recv() => break "stop request",
            _ = fault_check.tick() => {
                reserve.tick();
                if let Some(fault) = executor.handle().fatal() {
                    // Name the failing component; the faulted connection is
                    // never used again.
                    log::event(
                        "executor.fault",
                        json!({"component": fault.component(), "code": fault.code().as_str(),
                               "detail": bounded(&fault.to_string())}),
                    );
                    break "executor fault";
                }
                let current = fsx_core::executor::Clock::now(&ids::SystemClock);
                if current.saturating_sub(last_heartbeat) >= 10 {
                    crate::status::run_heartbeat(&cfg.storage.path, &epoch, now, current);
                    last_heartbeat = current;
                }
            }
            _ = renewals.tick() => {
                // Writes and syncs files: not on the thread that serves.
                let shared = shared.clone();
                drop(tokio::task::spawn_blocking(move || shared.renew()));
            }
            Some(_) = links.join_next(), if !links.is_empty() => {}
        }
    };
    log::event(
        "draining",
        json!({"reason": reason, "drainMs": cfg.limits.drain_ms}),
    );
    drop(listener);
    let _ = stop_tx.send(true);
    let budget = Duration::from_millis(cfg.limits.drain_ms) + EXIT_SLACK;
    let drained = async { while links.join_next().await.is_some() {} };
    tokio::select! {
        r = tokio::time::timeout(budget, drained) => {
            if r.is_err() {
                log::event("stopped", json!({"clean": false, "reason": "drain budget exceeded"}));
                return Err(Failure::Runtime("drain budget exceeded".into()));
            }
        }
        _ = async {
            tokio::select! {
                _ = signals.recv() => {}
                Some(()) = stop_req.recv() => {}
            }
        } => {
            log::event("stopped", json!({"clean": false, "reason": "second stop request"}));
            return Err(Failure::Runtime("stopped before drain completed".into()));
        }
    }
    log::event("stopped", json!({"clean": true, "reason": reason}));
    Ok(reason)
}

/// `[inventory.drops]` at startup: with `clear_on_restart` every open drop
/// closes (`drop.cleared`), each in its own durable transaction; otherwise
/// open drops take the configured lifetime from their last change. A fault
/// here fails startup like any storage fault: nothing is served.
fn drop_startup(
    cfg: &Config,
    storage: &mut SqliteStorage,
    era: &fsx_types::EraId,
) -> Result<(), Failure> {
    let Some(drops) = cfg.inventory.as_ref().and_then(|i| i.drops.as_ref()) else {
        return Ok(());
    };
    let now = fsx_core::executor::Clock::now(&ids::SystemClock);
    if drops.clear_on_restart {
        let cleared = storage
            .clear_drops(era, now)
            .map_err(|f| Failure::Runtime(format!("clearing drops: {f}")))?;
        log::event("drops.cleared", json!({"closed": cleared}));
    } else {
        let changed = storage
            .rederive_drop_expiry(drops.lifetime_minutes, now)
            .map_err(|f| Failure::Runtime(format!("drop lifetimes: {f}")))?;
        log::event(
            "drops.kept",
            json!({"lifetimeMinutes": drops.lifetime_minutes, "rederived": changed}),
        );
    }
    Ok(())
}

/// The `storage.reserve` startup event: the reserve, the free space and
/// whether writes stop at it.
fn reserve_fields(reserve: &Reserve, free: &std::io::Result<u64>) -> serde_json::Value {
    let mib = |b: u64| b / (1024 * 1024);
    match free {
        Ok(free) => json!({
            "reserveMib": mib(reserve.bytes()), "freeMib": mib(*free), "enforced": true,
            "reached": reserve.check().is_some(),
        }),
        Err(e) => json!({
            "reserveMib": mib(reserve.bytes()), "enforced": false,
            "reason": "free space could not be measured", "error": e.kind().to_string(),
        }),
    }
}

/// The `storage.flush` startup event: how long the disk takes to make a
/// write durable, with advice when that is slow. It never stops a start.
fn flush_fields(db: &std::path::Path) -> serde_json::Value {
    match fsx_storage::disk::flush_time(db) {
        Ok(time) => {
            let ms = time.as_micros() as f64 / 1000.0;
            if time < fsx_storage::disk::SLOW_FLUSH {
                return json!({"flushMs": ms, "slow": false});
            }
            json!({
                "flushMs": ms, "slow": true,
                "advice": "this disk is slow to save; keep the world on a local SSD, \
                           not on a network share or a hard disk",
            })
        }
        Err(e) => json!({"reason": "could not be measured", "error": e.kind().to_string()}),
    }
}

/// Report when the reserve is reached and when space returns, once each.
struct ReserveWatch {
    reserve: Option<Reserve>,
    reached: bool,
}

impl ReserveWatch {
    fn new(cfg: &Config) -> ReserveWatch {
        let reserve = Reserve::from_mib(&cfg.storage.path, cfg.storage.reserve_mib);
        let measured = reserve.probe().is_ok();
        ReserveWatch {
            reached: measured && reserve.check().is_some(),
            reserve: measured.then_some(reserve),
        }
    }

    fn tick(&mut self) {
        let Some(reserve) = &self.reserve else {
            return;
        };
        let reached = reserve.check().is_some();
        if reached != self.reached {
            self.reached = reached;
            let event = if reached {
                "storage.reserve_reached"
            } else {
                "storage.reserve_recovered"
            };
            log::event(
                event,
                json!({"reserveMib": reserve.bytes() / (1024 * 1024)}),
            );
        }
    }
}

/// At most 200 bytes of diagnostic text, cut at a character boundary.
fn bounded(text: &str) -> &str {
    let mut end = text.len().min(200);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn remove_pending(shared: &Shared, serial: u64) {
    shared
        .pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(s, _)| *s != serial);
}

async fn connection(
    tcp: TcpStream,
    shared: Arc<Shared>,
    ctx: Ctx,
    serial: u64,
    mut cancel: oneshot::Receiver<()>,
) {
    let deadline = Duration::from_millis(shared.cfg.limits.handshake_ms);
    let outcome = tokio::select! {
        r = tokio::time::timeout(deadline, handshake(tcp, &shared)) => match r {
            Ok(r) => r,
            Err(_) => Err("handshake deadline".into()),
        },
        _ = &mut cancel => Err("evicted to free a handshake slot".into()),
    };
    remove_pending(&shared, serial);
    let (mut stream, decoder, pending, hello) = match outcome {
        Ok(h) => h,
        Err(reason) => {
            log::limited("handshake.failed", json!({"reason": reason}));
            return;
        }
    };
    if let Some(reason) = incompatibility(&hello, &shared.cfg) {
        log::limited("handshake.refused", json!({"reason": reason}));
        refuse(stream, ErrorCode::Incompatible, &reason).await;
        return;
    }
    // Claim the single active slot without holding the lock across an await.
    let claimed = {
        let mut active = shared.active.lock().unwrap_or_else(|e| e.into_inner());
        !std::mem::replace(&mut *active, true)
    };
    if !claimed {
        log::limited(
            "handshake.refused",
            json!({"reason": "another adapter is active"}),
        );
        refuse(stream, ErrorCode::Unavailable, "another adapter is active").await;
        return;
    }
    let _slot = ActiveSlot(shared.clone());
    let link_id = match ids::random_hex128() {
        Ok(id) => id,
        Err(_) => return,
    };
    let max_frame = hello.max_frame.min(MAX_FRAME as u32) as usize;
    let mut decoder = decoder;
    decoder.tighten(max_frame);
    let mut welcome = json!({
        "kind": "welcome",
        "world": shared.cfg.world.as_str(),
        "v": wire::VERSION,
        "epoch": ctx.epoch,
        "linkId": link_id,
        "era": ctx.era,
        "enabled": shared.cfg.modules,
        "maxFrame": max_frame,
        "maxInFlight": shared.cfg.limits.max_in_flight + shared.cfg.limits.waiting,
    });
    if hello.accepts.iter().any(|a| a == "adapter") {
        welcome["adapter"] = crate::adapter_ext::welcome(&shared.cfg);
    }
    let Ok(frame) = encode(welcome.to_string().as_bytes(), max_frame) else {
        return;
    };
    if stream.write_all(&frame).await.is_err() {
        return;
    }
    log::limited(
        "link.active",
        json!({"linkId": link_id, "maxFrame": max_frame}),
    );
    let asked = |name: &str| hello.accepts.iter().any(|a| a == name);
    let accepts = link::Accepts {
        audit: asked("audit"),
        money_changes: asked("moneyChanges"),
    };
    let _end = link::run(stream, ctx, link_id, max_frame, decoder, pending, accepts).await;
}

type Handshake = (TlsStream<TcpStream>, Decoder, Vec<Vec<u8>>, wire::Hello);

async fn handshake(tcp: TcpStream, shared: &Shared) -> Result<Handshake, String> {
    let acceptor = shared
        .acceptor
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let mut stream = acceptor
        .accept(tcp)
        .await
        .map_err(|e| format!("tls: {e}"))?;
    if stream.get_ref().1.alpn_protocol() != Some(tls::ALPN) {
        return Err("tls: missing fsx/1 ALPN".into());
    }
    let mut decoder = Decoder::new(MAX_FRAME);
    let mut frames = Vec::new();
    let mut buf = [0u8; 4_096];
    // The partial-frame limit applies to hello as to every other frame.
    let frame_limit = Duration::from_millis(shared.cfg.limits.frame_ms);
    let mut started: Option<Instant> = None;
    while frames.is_empty() {
        let read = stream.read(&mut buf);
        let n = match started {
            Some(t) => tokio::time::timeout_at((t + frame_limit).into(), read)
                .await
                .map_err(|_| "hello frame deadline".to_string())?,
            None => read.await,
        }
        .map_err(|e| format!("read: {}", e.kind()))?;
        if n == 0 {
            return Err("closed before hello".into());
        }
        started.get_or_insert_with(Instant::now);
        decoder
            .push(&buf[..n], &mut frames)
            .map_err(|e| format!("framing: {}", e.code()))?;
    }
    let first = frames.remove(0);
    let obj = parse_object(&first, fsx_protocol::WIRE).map_err(|e| format!("hello: {e}"))?;
    let hello = wire::parse_hello(&obj).map_err(|v| hello_violation(&v.0))?;
    Ok((stream, decoder, frames, hello))
}

/// A refused hello as `handshake.failed` logs it. The name of an unknown
/// field is the peer's choice and could carry an identifier, so it is not
/// echoed; every other reason names only this build's fields.
fn hello_violation(message: &str) -> String {
    if message.starts_with("unknown field") {
        "hello: unknown field".into()
    } else {
        format!("hello: {message}")
    }
}

async fn refuse(mut stream: TlsStream<TcpStream>, code: ErrorCode, message: &str) {
    if let Ok(frame) = encode(
        wire::refused(code, message).to_string().as_bytes(),
        MIN_FRAME as usize,
    ) {
        let _ = tokio::time::timeout(REFUSAL_GRACE, async {
            let _ = stream.write_all(&frame).await;
            let _ = stream.shutdown().await;
        })
        .await;
    }
}

fn incompatibility(hello: &wire::Hello, cfg: &Config) -> Option<String> {
    if hello.world != cfg.world {
        return Some("world mismatch".into());
    }
    if !hello.versions.iter().any(|v| v == wire::VERSION) {
        return Some("no common wire version".into());
    }
    if hello.required.iter().any(|m| !cfg.modules.contains(m)) {
        return Some("a required module is not enabled".into());
    }
    // The negotiated frame must carry the core's largest result.
    let floor = floor::required();
    if hello.max_frame < floor {
        return Some(format!(
            "maxFrame must be at least {floor} to carry the largest list result"
        ));
    }
    None
}

#[path = "frame_floor.rs"]
mod floor;

/// OS stop signals, registered once so none is missed between waits.
struct Signals {
    #[cfg(unix)]
    streams: Option<(tokio::signal::unix::Signal, tokio::signal::unix::Signal)>,
    #[cfg(windows)]
    streams: Option<(
        tokio::signal::windows::CtrlC,
        tokio::signal::windows::CtrlBreak,
        tokio::signal::windows::CtrlClose,
        tokio::signal::windows::CtrlShutdown,
    )>,
}

impl Signals {
    #[cfg(unix)]
    fn new() -> Signals {
        use tokio::signal::unix::{SignalKind, signal};
        let streams = match (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) {
            (Ok(term), Ok(int)) => Some((term, int)),
            _ => None,
        };
        Signals { streams }
    }

    #[cfg(windows)]
    fn new() -> Signals {
        use tokio::signal::windows;
        let streams = match (
            windows::ctrl_c(),
            windows::ctrl_break(),
            windows::ctrl_close(),
            windows::ctrl_shutdown(),
        ) {
            (Ok(c), Ok(b), Ok(close), Ok(shut)) => Some((c, b, close, shut)),
            _ => None,
        };
        Signals { streams }
    }

    async fn recv(&mut self) {
        match &mut self.streams {
            #[cfg(unix)]
            Some((term, int)) => {
                tokio::select! {
                    _ = term.recv() => {}
                    _ = int.recv() => {}
                }
            }
            #[cfg(windows)]
            Some((c, b, close, shut)) => {
                tokio::select! {
                    _ = c.recv() => {}
                    _ = b.recv() => {}
                    _ = close.recv() => {}
                    _ = shut.recv() => {}
                }
            }
            None => std::future::pending().await,
        }
    }
}
