// SPDX-License-Identifier: GPL-3.0-only
//! The core renews its credential profile by itself.
//!
//! From the middle of a profile's life on, the core replaces it when it
//! starts, or within [`CHECK_EVERY`] while it runs. Until the old profile
//! runs out both are trusted: the new `adapter.cfg` names both roots, and
//! the core shows its old certificate as long as that is valid (`tls.rs`).
//!
//! `adapter/adapter.cfg` gets its new contents in place, so FXServer takes
//! them at its next start and the operator's rights on the file and its
//! folders stay. The new profile is written whole to `next/` first. From
//! then on a renewal that stops is finished by the next start.
//!
//! A profile that ran out while the core was stopped is renewed too. A
//! renewal that cannot be written keeps the profile there is: only one that
//! is no longer usable refuses startup.
//!
//! `[adapter] renew_credentials = false` turns this off. It also stays off
//! when `adapter.cfg` was moved out of the profile: FXServer would not get
//! the new one.

use crate::config::Config;
use crate::credentials::{self, DEFAULT_DAYS, PREVIOUS, io, profile_dir};
use crate::{log, tls};
use rustls::ServerConfig;
use serde_json::json;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// How often a running core looks whether a renewal is due.
pub const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// `status` and the start of the core warn below this many days.
pub const WARN_DAYS: i64 = 14;

fn now() -> i64 {
    fsx_core::executor::Clock::now(&crate::ids::SystemClock)
}

/// A new profile that is still being written.
const STAGED: &str = "next.tmp";
/// A complete new profile on its way into place.
const READY: &str = "next";
/// What the core reads itself, and whether it holds a key.
const CORE_FILES: [(&str, bool); 4] = [
    ("ca.pem", false),
    ("core.pem", false),
    ("core.key.pem", true),
    ("adapter.sha256", false),
];
/// The adapter's own files, written in place. FXServer loads the first.
const ADAPTER_FILES: [&str; 2] = [ADAPTER_CFG, "adapter/adapter.json"];
const ADAPTER_CFG: &str = "adapter/adapter.cfg";

fn holds((from, to): (i64, i64), now: i64) -> bool {
    (from..to).contains(&now)
}

fn past_half((from, to): (i64, i64), now: i64) -> bool {
    now.saturating_sub(from) >= to.saturating_sub(from) / 2
}

/// Whether a renewal stopped midway and waits for the next look.
pub fn unfinished(cfg: &Config) -> bool {
    profile_dir(cfg).join(READY).exists()
}

/// Whether the core replaces the profile at its next look, or finishes a
/// change that stopped midway. A profile from the future was made with a
/// wrong clock: a starting core replaces that too, a running one waits.
pub fn due(cfg: &Config, running: bool) -> bool {
    let dir = profile_dir(cfg);
    if credentials::interrupted(&dir) || unfinished(cfg) {
        return true;
    }
    cfg.adapter.renew_credentials
        && dir.join(ADAPTER_CFG).is_file()
        && tls::lifetime(&dir)
            .is_ok_and(|life| past_half(life, now()) || (!running && now() < life.0))
}

/// Check the profile before anything else is touched: it is usable, or it
/// is one the core can replace when it starts.
pub fn preflight(cfg: &Config) -> Result<(), String> {
    let Err(e) = tls::load(cfg) else {
        return Ok(());
    };
    if !due(cfg, false) {
        return Err(e);
    }
    let dir = profile_dir(cfg);
    if credentials::interrupted(&dir) {
        return Ok(());
    }
    replaceable(&dir).map_err(|why| format!("{e}; the core cannot renew it: {why}"))
}

/// Whether the core may write all a renewal writes, and still trusts the
/// key it would keep.
fn replaceable(dir: &Path) -> Result<(), String> {
    let key = dir.join("core.key.pem");
    if key.exists() {
        tls::check_key_permissions(&key)?;
    }
    for path in ADAPTER_FILES.map(|name| dir.join(name)) {
        if path.is_file() {
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .map_err(io(&path))?;
        }
    }
    Ok(())
}

/// Renew what is due and load the result. The caller holds the world lock.
pub fn server_config(cfg: &Config, running: bool) -> Result<Arc<ServerConfig>, String> {
    if due(cfg, running)
        && let Err(e) = renew(cfg, running)
    {
        log::event("credentials.renewal_failed", json!({"error": e}));
    }
    let creds = tls::load(cfg)?;
    if creds.days_left < WARN_DAYS {
        log::event("credentials.expiring", json!({"daysLeft": creds.days_left}));
    }
    let previous = tls::load_previous(cfg).unwrap_or_else(|e| {
        log::event("credentials.previous_refused", json!({"error": e}));
        None
    });
    tls::server_config(cfg, creds, previous)
}

fn renew(cfg: &Config, running: bool) -> Result<(), String> {
    let dir = profile_dir(cfg);
    let mut stopped = credentials::settle(&dir)?;
    if unfinished(cfg) {
        put_in_place(&dir)?;
        stopped = Some("finished");
    }
    if let Some(how) = stopped {
        log::event("credentials.settled", json!({"interruptedRotation": how}));
        if !due(cfg, running) {
            return Ok(());
        }
    }
    replaceable(&dir)?;
    let staged = dir.join(STAGED);
    remove(&staged)?;
    let made = stage(cfg, &dir, &staged);
    if made.is_err() {
        // Best effort: the next renewal starts with a clean folder too.
        let _ = remove(&staged);
    }
    let out = made?;
    put_in_place(&dir)?;
    log::event(
        "credentials.renewed",
        json!({"profile": cfg.adapter.credential_profile, "days": out["days"],
               "next": "restart FXServer before the old credentials run out"}),
    );
    Ok(())
}

/// Write the new profile, with what is kept of the old one, to `staged` and
/// call it ready. Changes nothing else.
fn stage(cfg: &Config, dir: &Path, staged: &Path) -> Result<serde_json::Value, String> {
    let old = kept(dir);
    let ca = old.join("ca.pem");
    let ca = std::fs::read_to_string(&ca).map_err(io(&ca))?;
    let out = credentials::generate(cfg, staged, DEFAULT_DAYS, Some(&ca))?;
    let previous = staged.join(PREVIOUS);
    credentials::private_dirs(&previous)?;
    for (name, secret) in CORE_FILES {
        let path = old.join(name);
        let text = std::fs::read_to_string(&path).map_err(io(&path))?;
        credentials::write(&previous.join(name), &text, secret)?;
    }
    let ready = dir.join(READY);
    std::fs::rename(staged, &ready).map_err(io(staged))?;
    credentials::sync_parent(&ready)?;
    Ok(out)
}

/// The profile FXServer may still hold: the current one, or the one before
/// it when only that is valid now, after a renewal under a wrong clock.
fn kept(dir: &Path) -> PathBuf {
    let valid = |dir: &Path| tls::lifetime(dir).is_ok_and(|life| holds(life, now()));
    let previous = dir.join(PREVIOUS);
    if !valid(dir) && valid(&previous) {
        previous
    } else {
        dir.to_owned()
    }
}

/// Move `next/` into place, file by file. Done again from any point after a
/// stop, it ends the same: what is already in place is gone from `next/`,
/// and the adapter's files are written again.
fn put_in_place(dir: &Path) -> Result<(), String> {
    let ready = dir.join(READY);
    let mut moves = vec![PREVIOUS];
    moves.extend(CORE_FILES.map(|(name, _)| name));
    for name in moves {
        let from = ready.join(name);
        if from.exists() {
            let to = dir.join(name);
            if to.is_dir() {
                remove(&to)?;
            }
            std::fs::rename(&from, &to).map_err(io(&from))?;
        }
    }
    for name in ADAPTER_FILES {
        let (from, to) = (ready.join(name), dir.join(name));
        if to.is_file() {
            let text = std::fs::read(&from).map_err(io(&from))?;
            std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&to)
                .and_then(|mut f| f.write_all(&text).and_then(|()| f.sync_all()))
                .map_err(io(&to))?;
        }
    }
    credentials::sync_parent(&ready)?;
    remove(&ready)
}

fn remove(dir: &Path) -> Result<(), String> {
    if !dir.exists() {
        return Ok(());
    }
    std::fs::remove_dir_all(dir).map_err(io(dir))
}
