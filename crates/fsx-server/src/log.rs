// SPDX-License-Identifier: GPL-3.0-only
//! Structured diagnostics: one JSON object per line on standard error.
//! Callers pass only bounded, non-secret fields. Never log payloads, keys or
//! raw identifiers.

use serde_json::{Map, Value};
use std::sync::OnceLock;
use std::time::Instant;

static START: OnceLock<Instant> = OnceLock::new();

/// Milliseconds on this process's monotonic clock.
pub fn now_ms() -> u64 {
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

pub fn event(name: &str, fields: Value) {
    let mut line = Map::new();
    line.insert("t".into(), now_ms().into());
    line.insert("event".into(), name.into());
    if let Value::Object(extra) = fields {
        line.extend(extra);
    }
    eprintln!("{}", Value::Object(line));
}

/// Events allowed per name in each one-second window before suppression.
const PER_SECOND: u32 = 20;

struct Window {
    start_ms: u64,
    count: u32,
    suppressed: u64,
}

static WINDOWS: std::sync::Mutex<Option<std::collections::HashMap<&'static str, Window>>> =
    std::sync::Mutex::new(None);

/// Rate-limited event for anything a peer can trigger repeatedly. Excess
/// events are counted and reported as `log.suppressed`.
pub fn limited(name: &'static str, fields: Value) {
    let now = now_ms();
    let mut summary = None;
    let allowed = {
        let mut guard = WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
        let w = guard
            .get_or_insert_with(Default::default)
            .entry(name)
            .or_insert(Window {
                start_ms: now,
                count: 0,
                suppressed: 0,
            });
        if now.saturating_sub(w.start_ms) >= 1_000 {
            if w.suppressed > 0 {
                summary = Some(w.suppressed);
            }
            *w = Window {
                start_ms: now,
                count: 0,
                suppressed: 0,
            };
        }
        if w.count < PER_SECOND {
            w.count += 1;
            true
        } else {
            w.suppressed += 1;
            false
        }
    };
    if let Some(count) = summary {
        event(
            "log.suppressed",
            serde_json::json!({"for": name, "count": count}),
        );
    }
    if allowed {
        event(name, fields);
    }
}

/// Report suppressed counts that no later event has flushed.
pub fn flush_suppressed() {
    let mut guard = WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = guard.as_mut() {
        for (name, w) in map.iter_mut() {
            if w.suppressed > 0 {
                event(
                    "log.suppressed",
                    serde_json::json!({"for": name, "count": w.suppressed}),
                );
                w.suppressed = 0;
            }
        }
    }
}
