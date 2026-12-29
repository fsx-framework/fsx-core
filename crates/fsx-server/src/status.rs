// SPDX-License-Identifier: GPL-3.0-only
//! `fsx-server status`: a redacted readiness report with actionable failure
//! reasons, read offline.
//!
//! It never takes the world lock and never writes: it runs beside a serving
//! core like `check`. It reports component versions, the world, its schema
//! against this build, the open era and last durable sequence, whether a
//! core owns the world, the WAL size, credential expiry, the newest backup
//! in the backup directory and its age against the 15-minute recovery
//! point objective, and how the last `serve` ended. It prints no key, token
//! or credential content. It is cheap: the integrity and invariant scans
//! stay with `check` and `reconcile`.
//!
//! Queue pressure and in-flight work need an online control path. Linux has
//! none yet (SIGTERM only) and the Windows stop pipe takes only a stop
//! request, so the report marks that part pending instead of guessing.
//!
//! `serve` records its run beside the database (`<db>.run.json`): written
//! as `running` once it listens, advances `lastAliveAt` every 10 seconds,
//! and replaces the record at exit with how it stopped. A
//! start that fails before listening leaves the previous record. A record
//! still `running` while no core owns the world means the last run ended
//! without a clean stop.

use crate::config::Config;
use crate::{Failure, flag, log};
use fsx_storage::backup::newest;
use fsx_storage::{Access, StorageError, WorldLock, describe, migrate, sidecar};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Backup policy: at most 15 minutes of exposure on host loss.
pub const RECOVERY_POINT_SECS: i64 = 15 * 60;
/// Where `serve` records its last run.
pub fn run_record(db: &Path) -> PathBuf {
    sidecar(db, ".run.json")
}

/// Replace the run record atomically. A failure is logged, never fatal: the
/// record is advisory.
fn write_run(db: &Path, record: &Value) {
    let path = run_record(db);
    let staging = sidecar(&path, ".tmp");
    let written = std::fs::write(&staging, format!("{record}\n"))
        .and_then(|()| std::fs::rename(&staging, &path));
    if let Err(e) = written {
        log::event("run_record.failed", json!({"error": e.kind().to_string()}));
    }
}

/// `serve` owns the world and listens from now on.
pub fn run_started(db: &Path, epoch: &str, now: i64) {
    write_run(
        db,
        &json!({"state": "running", "startedAt": now, "epoch": epoch,
                "lastAliveAt": now, "fsxServer": env!("CARGO_PKG_VERSION")}),
    );
}

/// Advance the run's advisory liveness watermark. A crash can only be
/// credited as playtime through the last recorded watermark, not restart.
pub fn run_heartbeat(db: &Path, epoch: &str, started: i64, now: i64) {
    write_run(
        db,
        &json!({"state": "running", "startedAt": started, "epoch": epoch,
                "lastAliveAt": now, "fsxServer": env!("CARGO_PKG_VERSION")}),
    );
}

/// End time for orphaned selections from the previous run. The record is
/// advisory, so a missing or damaged record conservatively credits no time
/// beyond the latest selection; the storage routine clamps earlier ends.
pub fn crash_playtime_end(db: &Path, now_ms: i64) -> i64 {
    let Ok(bytes) = std::fs::read(run_record(db)) else {
        return 0;
    };
    let Ok(record) = serde_json::from_slice::<Value>(&bytes) else {
        return 0;
    };
    let running = record.get("state").and_then(Value::as_str) == Some("running");
    let failed_stop = record.get("state").and_then(Value::as_str) == Some("stopped")
        && record.get("clean").and_then(Value::as_bool) == Some(false);
    if !running && !failed_stop {
        return 0;
    }
    record
        .get("lastAliveAt")
        .or_else(|| record.get("startedAt"))
        .and_then(Value::as_i64)
        .filter(|&at| at >= 0)
        .map_or(0, |at| at.saturating_mul(1000).min(now_ms))
}

/// `serve` is about to release the world. `clean` is a completed drain.
pub fn run_stopped(db: &Path, epoch: &str, started: i64, now: i64, clean: bool, reason: &str) {
    let last_alive = crash_playtime_end(db, now.saturating_mul(1000)) / 1000;
    write_run(
        db,
        &json!({"state": "stopped", "clean": clean, "reason": reason, "startedAt": started,
                "stoppedAt": now, "lastAliveAt": last_alive,
                "epoch": epoch, "fsxServer": env!("CARGO_PKG_VERSION")}),
    );
}

/// One actionable finding.
fn finding(code: &str, message: impl Into<String>, action: &str) -> Value {
    json!({"code": code, "message": message.into(), "action": action})
}

struct Findings {
    failures: Vec<Value>,
    warnings: Vec<Value>,
}

/// `fsx-server status --config FILE [--backups DIR]`. Exits 0 when the world
/// is ready to serve, 2 with the same report when it is not.
pub fn report(cfg: &Config, flags: &[String]) -> Result<Value, Failure> {
    let now_ms = crate::unix_now_ms();
    let now = now_ms.div_euclid(1000);
    let mut f = Findings {
        failures: Vec::new(),
        warnings: Vec::new(),
    };
    let db = &cfg.storage.path;
    let owned = WorldLock::is_held(db).unwrap_or(false);
    let storage = storage(cfg, owned, &mut f);
    let credentials = match crate::tls::load(cfg) {
        Ok(c) => {
            if c.days_left < crate::renewal::WARN_DAYS {
                f.warnings.push(finding(
                    "credentials_expiring",
                    format!("the credential profile expires in {} day(s)", c.days_left),
                    "schedule and test a credential rotation",
                ));
            }
            if crate::renewal::unfinished(cfg) {
                f.warnings.push(finding(
                    "credentials_unfinished",
                    "a renewal of the credential profile stopped midway",
                    "read `credentials.renewal_failed` in the core's log; the core tries again at its next start",
                ));
            }
            json!({"profile": cfg.adapter.credential_profile, "daysLeft": c.days_left})
        }
        Err(e) if crate::renewal::preflight(cfg).is_ok() => {
            f.warnings.push(finding(
                "credentials_renewal",
                e,
                "start the core, which renews the profile, then restart FXServer",
            ));
            json!({"profile": cfg.adapter.credential_profile, "renewal": true})
        }
        Err(e) => {
            f.failures.push(finding(
                "credentials",
                e,
                "run provision for a new installation, or repair the credential profile",
            ));
            json!({"profile": cfg.adapter.credential_profile, "usable": false})
        }
    };
    let dir = flag(flags, "--backups")
        .map(|d| crate::config::native(Path::new(d)))
        .unwrap_or_else(|| cfg.dir.join("backups"));
    let backups = backups(cfg, &dir, now, &mut f);
    let last_run = last_run(db, owned, &mut f);
    let ready = f.failures.is_empty();
    let mut out = json!({
        "ok": ready,
        "ready": ready,
        "world": cfg.world.as_str(),
        "configDigest": cfg.digest(),
        "modules": cfg.modules,
        "versions": crate::version(),
        "storage": storage,
        "credentials": credentials,
        "backups": backups,
        "lastRun": last_run,
        "online": {
            "available": false,
            "pending": "queue pressure and in-flight work need an online control path; \
                        Linux has none yet (SIGTERM only) and the Windows stop pipe takes only stop",
        },
        "failures": f.failures,
        "warnings": f.warnings,
        "at": now,
    });
    if let Some(v) = out["versions"].as_object_mut() {
        v.remove("ok");
    }
    log::event("status.reported", json!({"ready": ready}));
    if ready {
        Ok(out)
    } else {
        out["error"] =
            json!({"kind": "status", "message": "the world is not ready to serve; see failures"});
        Err(Failure::Report(out))
    }
}

/// Schema, era and sequence, read-only, at any schema this build knows.
fn storage(cfg: &Config, owned: bool, f: &mut Findings) -> Value {
    let db = &cfg.storage.path;
    let wal = std::fs::metadata(sidecar(db, "-wal")).map_or(0, |m| m.len());
    let mut out = json!({
        "exists": db.exists(),
        "head": migrate::head(),
        "ownedByRunningCore": owned,
        "walBytes": wal,
    });
    let opened = fsx_storage::open(db, Access::ReadOnly).and_then(|conn| {
        let plan = migrate::plan(&conn)?;
        let info = describe(&conn, &cfg.world)?;
        Ok((plan, info))
    });
    match opened {
        Ok((plan, info)) => {
            out["schema"] = info.schema.into();
            out["era"] = info.era.as_str().into();
            out["lastSequence"] = info.last_sequence.to_string().into();
            if plan.is_current()
                && cfg.inventory.is_some()
                && let Some(containers) = containers(cfg)
            {
                out["containers"] = containers;
            }
            if !plan.is_current() {
                f.failures.push(finding(
                    "schema_behind",
                    format!(
                        "world schema is version {}, this build needs {}",
                        plan.current, plan.head
                    ),
                    "back up, then run migrate --plan and migrate --apply",
                ));
            }
        }
        Err(e) => {
            let (code, action) = if !db.exists() && fsx_storage::backup::restore_incomplete(db) {
                (
                    "restore_incomplete",
                    "remove the staging directory and restore again",
                )
            } else if !db.exists() {
                (
                    "world_missing",
                    "run init for a new world, or restore a backup",
                )
            } else if matches!(e, StorageError::Refused(_)) {
                (
                    "storage_refused",
                    "fix the configuration or the database named in the message",
                )
            } else {
                ("storage_failed", "inspect the storage and retry")
            };
            f.failures.push(finding(code, e.message(), action));
        }
    }
    out
}

/// Stashes and drops at a current schema: open drops and what
/// the next start does with them, and the stash containers. Best effort:
/// `status` reports what it can read.
fn containers(cfg: &Config) -> Option<Value> {
    let conn = fsx_storage::open(&cfg.storage.path, Access::ReadOnly).ok()?;
    let count = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).ok();
    let open = count("SELECT count(*) FROM containers WHERE kind = 'drop' AND closed_at IS NULL")?;
    let drops = cfg.inventory.as_ref().and_then(|i| i.drops.as_ref());
    Some(json!({
        "openDrops": open,
        "closedDrops": count(
            "SELECT count(*) FROM containers WHERE kind = 'drop' AND closed_at IS NOT NULL"
        )?,
        "clearOnRestart": drops.map(|d| d.clear_on_restart),
        "stashes": cfg.inventory.as_ref().map_or(0, |i| i.stashes.len()),
        "stashContainers": count("SELECT count(*) FROM containers WHERE kind = 'stash'")?,
    }))
}

/// The newest backup of this world in `dir`, by its manifest.
fn backups(cfg: &Config, dir: &Path, now: i64, f: &mut Findings) -> Value {
    let action = "run backup, then verify-backup";
    match newest(dir, &cfg.world) {
        Ok((Some((file, m)), count)) => {
            let age = now.saturating_sub(m.created_at);
            let verified = fsx_storage::backup::verified_at(&file, &m);
            if age > RECOVERY_POINT_SECS {
                f.warnings.push(finding(
                    "backup_old",
                    format!(
                        "the newest backup is {age} s old; the recovery point objective is {RECOVERY_POINT_SECS} s"
                    ),
                    action,
                ));
            }
            json!({"dir": dir.display().to_string(), "count": count, "newest": {
                "file": file.display().to_string(),
                "createdAt": m.created_at,
                "ageSecs": age,
                "schema": m.schema,
                "lastSequence": m.last_sequence.to_string(),
                // As recorded by backup --verify or verify-backup; status
                // itself never reads the image.
                "verified": verified.map_or_else(|| json!("not checked"), |_| json!(true)),
                "verifiedAt": verified,
            }, "objectiveSecs": RECOVERY_POINT_SECS})
        }
        Ok((None, _)) => {
            f.warnings.push(finding(
                "no_backup",
                format!("no backup of this world in {}", dir.display()),
                action,
            ));
            json!({"dir": dir.display().to_string(), "count": 0, "newest": null,
                   "objectiveSecs": RECOVERY_POINT_SECS})
        }
        Err(e) => {
            f.warnings
                .push(finding("backup_unreadable", e.message(), action));
            json!({"dir": dir.display().to_string(), "readable": false})
        }
    }
}

/// How the last `serve` ended, if it recorded its run.
fn last_run(db: &Path, owned: bool, f: &mut Findings) -> Value {
    let Some(record) = std::fs::read_to_string(run_record(db))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .filter(Value::is_object)
    else {
        return Value::Null;
    };
    let running = record["state"] == "running";
    if running && !owned {
        f.warnings.push(finding(
            "last_run_interrupted",
            "the last serve did not record a stop: it was killed or lost its host",
            "run check and reconcile before serving again",
        ));
    } else if record["state"] == "stopped" && record["clean"] != true {
        f.warnings.push(finding(
            "last_run_unclean",
            "the last serve stopped without completing its drain",
            "run check and reconcile before serving again",
        ));
    }
    record
}
