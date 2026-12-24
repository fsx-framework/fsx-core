// SPDX-License-Identifier: GPL-3.0-only
//! `fsx-server characters list --config FILE`: the character IDs that the
//! offline grant tools take.
//!
//! Characters are created in game. This command only reads: it opens the
//! world read-only without the world lock, like `check`, so it also runs
//! beside a serving core. Each entry has the character's ID, slot, display
//! name, status, creation time and its account's ID, a random token that
//! only groups one player's characters. A provider identifier, such as a
//! FiveM license, is never read or printed.

use crate::config::Config;
use crate::{Failure, USAGE, load};
use fsx_storage::Access;
use serde_json::{Value, json};

/// `fsx-server characters ...`.
pub fn command(args: &[String]) -> Result<Value, Failure> {
    match args.first().map(String::as_str) {
        Some("list") => {
            let (cfg, flags) = load(&args[1..], &["--account"])?;
            list(&cfg, crate::flag(&flags, "--account"))
        }
        Some("restore") => {
            let (cfg, flags) = load(&args[1..], &["--character", "--operator"])?;
            crate::identity_ext::restore_cli(&cfg, &flags)
        }
        Some(sub @ ("rename" | "delete")) => crate::identity_admin::characters_cli(sub, &args[1..]),
        _ => Err(Failure::Usage(format!(
            "characters needs a subcommand: list, restore, rename or delete\n{USAGE}"
        ))),
    }
}

/// Every character, or with `--account ID` that account's characters and
/// its slots. Read-only.
fn list(cfg: &Config, account: Option<&str>) -> Result<Value, Failure> {
    let db = &cfg.storage.path;
    if !db.exists() {
        fsx_storage::backup::refuse_incomplete_restore(db)?;
        return Err(Failure::Refused(format!(
            "world database {} does not exist; run init",
            db.display()
        )));
    }
    let conn = fsx_storage::open(db, Access::ReadOnly)?;
    fsx_storage::identify(&conn, &cfg.world)?;
    let mut rows = fsx_storage::characters::list(&conn, cfg.identity.settings.character_slots)?;
    if let Some(a) = account {
        rows.retain(|c| c.account_id == a);
    }
    let mut out = json!({
        "ok": true,
        "world": cfg.world.as_str(),
        "count": rows.len(),
        "characters": rows.iter().map(|c| json!({
            "characterId": c.character_id,
            "slot": c.slot,
            "displayName": c.display_name,
            "status": c.status,
            "createdAt": c.created_at,
            "accountId": c.account_id,
            "accountSlots": c.account_slots,
        })).collect::<Vec<_>>(),
    });
    if let Some(a) = account {
        let slots = match rows.first() {
            Some(c) => c.account_slots,
            None => {
                return Err(Failure::Refused(format!(
                    "no character belongs to account {a:.64}; characters list shows account IDs"
                )));
            }
        };
        out["account"] = json!({"accountId": a, "slots": slots});
    }
    Ok(out)
}
