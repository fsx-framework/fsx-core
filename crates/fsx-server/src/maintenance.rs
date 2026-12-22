// SPDX-License-Identifier: GPL-3.0-only
//! Offline maintenance commands:
//! `reconcile`, `era rotate` and `era prune`. Each takes the world lock, so
//! none runs beside a serving core.

use crate::config::Config;
use crate::{Failure, USAGE, flag, log, manifest_json, new_era, open_owned, unix_now};
use fsx_storage::Access;
use fsx_types::EraId;
use serde_json::{Value, json};
use std::path::Path;

/// `fsx-server reconcile`: read-only invariant checks over the world. Exits
/// nonzero with the full report when any check fails.
pub fn reconcile(cfg: &Config) -> Result<Value, Failure> {
    let (lock, conn) = open_owned(cfg, Access::ReadOnly)?;
    let info = fsx_storage::identify(&conn, &cfg.world)?;
    let settings = crate::money_ext::settings(cfg);
    let required = fsx_storage::reconcile::Required {
        bags: cfg.inventory.is_some(),
        statuses: cfg.status.is_some(),
    };
    let mut report = fsx_storage::reconcile::reconcile_with(&conn, settings.as_ref(), required)?;
    drop(conn);
    drop(lock);
    let passed = report["passed"] == true;
    report["world"] = cfg.world.as_str().into();
    report["era"] = info.era.as_str().into();
    report["schema"] = info.schema.into();
    report["ok"] = passed.into();
    log::event("reconcile.finished", json!({"passed": passed}));
    if passed {
        Ok(report)
    } else {
        report["error"] = json!({"kind": "reconcile", "message": "invariant checks failed; stop mutations and investigate"});
        Err(Failure::Report(report))
    }
}

/// `fsx-server era rotate`: seal the open operation era and open a fresh one
/// atomically, recording the recovery point. The next start sends the new
/// era in `welcome`, so adapters mint IDs only after a fresh handshake.
pub fn era_rotate(cfg: &Config) -> Result<Value, Failure> {
    let (lock, mut conn) = open_owned(cfg, Access::ReadWrite)?;
    let fresh = new_era()?;
    let r = fsx_storage::world::rotate_era(&mut conn, &cfg.world, &fresh, unix_now())?;
    drop(conn);
    drop(lock);
    log::event("era.rotated", json!({"lastSequence": r.last_sequence}));
    Ok(json!({
        "ok": true,
        "sealed": r.sealed.as_str(),
        "era": r.opened.as_str(),
        "recoveryPoint": {"lastSequence": r.last_sequence.to_string()},
        "next": "start the core; adapters handshake again to receive the new era",
    }))
}

/// `fsx-server era prune --era ID --backup FILE`: compact the receipts of a
/// sealed era at least seven days after its seal, only with a verified
/// backup that holds the era sealed with every receipt body being dropped.
/// Keys, sequences and audit links stay; a later lookup of an ID from the era
/// answers `HISTORY_UNAVAILABLE`.
pub fn era_prune(cfg: &Config, flags: &[String]) -> Result<Value, Failure> {
    let era = flag(flags, "--era")
        .ok_or_else(|| Failure::Usage(format!("--era is required\n{USAGE}")))?;
    let era = EraId::parse(era)
        .map_err(|_| Failure::Usage("--era must be a 32-character era ID".into()))?;
    let backup = flag(flags, "--backup").ok_or_else(|| {
        Failure::Usage(format!(
            "--backup FILE is required: a verified backup taken after the seal\n{USAGE}"
        ))
    })?;
    let (lock, mut conn) = open_owned(cfg, Access::ReadWrite)?;
    let p = fsx_storage::retention::prune_era(
        &mut conn,
        &cfg.world,
        &era,
        Path::new(backup),
        prune_clock(),
    )?;
    drop(conn);
    drop(lock);
    log::event(
        "era.pruned",
        json!({"receipts": p.receipts, "changed": p.changed}),
    );
    let mut out = json!({
        "ok": true,
        "era": p.era.as_str(),
        "state": "pruned",
        "changed": p.changed,
        "sealedAt": p.sealed_at,
        "prunedAt": p.pruned_at,
        "receipts": p.receipts,
    });
    if let Some(m) = &p.backup {
        out["backup"] = manifest_json(m);
    }
    Ok(out)
}

/// The prune clock. The schema refuses a prune stamped earlier than seven
/// days after the seal.
fn prune_clock() -> i64 {
    unix_now()
}
