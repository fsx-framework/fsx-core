// SPDX-License-Identifier: GPL-3.0-only
//! Group policy at startup and the offline supervisor grant.
//!
//! With the groups module enabled, `init`, `migrate --apply` and `serve`
//! seed the configured definitions as a new policy revision, or confirm the
//! world already holds them; `check` reports whether seeding is pending.
//! A change that would drop a grade or group with members refuses startup
//! with the exact group and grade. With groups disabled the stored policy
//! is only read, so its data is preserved.

use crate::config::Config;
use crate::{Failure, LOCK_WAIT, load, log, unix_now};
use fsx_domain::groups::{Grade, GroupId};
use fsx_storage::group_seed::{self, PolicyStatus};
use fsx_storage::rusqlite::Connection;
use fsx_storage::{Access, StorageError, WorldLock};
use fsx_types::CharacterId;
use serde_json::{Value, json};

fn enabled(cfg: &Config) -> bool {
    cfg.modules.iter().any(|m| m == "groups")
}

fn status_json(s: &PolicyStatus) -> Value {
    json!({"policyRevision": s.revision, "policyDigest": s.digest, "changed": s.changed})
}

/// Seed or confirm the configured policy. The caller holds the world lock.
/// Returns the status to report, or None when groups are disabled.
pub fn seed(cfg: &Config, conn: &mut Connection) -> Result<Option<Value>, StorageError> {
    if !enabled(cfg) {
        group_seed::without_policy(conn)?;
        return Ok(None);
    }
    let status = group_seed::seed(conn, &cfg.policy, unix_now())?;
    Ok(Some(applied(&status)))
}

/// Log a policy revision that was written, after its commit; the status
/// to report.
fn applied(status: &PolicyStatus) -> Value {
    if status.changed {
        log::event(
            "groups.policy_applied",
            json!({"revision": status.revision, "digest": status.digest}),
        );
    }
    status_json(status)
}

/// Read-only: whether seeding would change the world, for `check`.
pub fn verify(cfg: &Config, conn: &Connection) -> Result<Option<Value>, StorageError> {
    if !enabled(cfg) {
        return Ok(None);
    }
    let status = group_seed::verify(conn, &cfg.policy)?;
    let mut v = status_json(&status);
    v["pending"] = v["changed"].take();
    if let Some(o) = v.as_object_mut() {
        o.remove("changed");
    }
    Ok(Some(v))
}

fn flag<'a>(flags: &'a [String], name: &str) -> Result<&'a str, Failure> {
    crate::flag(flags, name)
        .ok_or_else(|| Failure::Usage(format!("{name} is required\n{}", crate::USAGE)))
}

/// `fsx-server groups grant --config FILE --character ID --group ID
/// --grade N --reason TEXT --operator NAME`: an audited membership grant,
/// offline only. The audit event names the operator.
pub fn command(args: &[String]) -> Result<Value, Failure> {
    if args.first().map(String::as_str) != Some("grant") {
        return Err(Failure::Usage(format!(
            "groups needs a subcommand: grant\n{}",
            crate::USAGE
        )));
    }
    let (cfg, flags) = load(
        &args[1..],
        &[
            "--character",
            "--group",
            "--grade",
            "--reason",
            "--operator",
        ],
    )?;
    if !enabled(&cfg) {
        return Err(Failure::Config(
            "groups grant needs module groups, which is not enabled".into(),
        ));
    }
    let character = CharacterId::parse(flag(&flags, "--character")?)
        .map_err(|_| Failure::Usage("--character is not a valid character ID".into()))?;
    let group = GroupId::parse(flag(&flags, "--group")?)
        .map_err(|_| Failure::Usage("--group is not a valid group ID".into()))?;
    let text = flag(&flags, "--grade")?;
    let grade = (!text.is_empty() && text.len() <= 3 && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse::<u32>().ok())
        .flatten()
        .and_then(|n| Grade::new(n).ok())
        .ok_or_else(|| Failure::Usage("--grade must be a number from 0 to 255".into()))?;
    let reason = flag(&flags, "--reason")?;
    group_seed::check_reason(reason)?;
    let operator = crate::operator(&flags)?;
    let Some(def) = cfg.policy.get(&group) else {
        return Err(Failure::Config(format!("group {group} is not configured")));
    };
    if !def.defines(grade) {
        return Err(Failure::Config(format!(
            "group {group} has no grade {}",
            grade.get()
        )));
    }
    // The same exclusive lock as the service: refused while a core runs.
    let db = &cfg.storage.path;
    fsx_storage::require_world(db)?;
    let _lock = WorldLock::acquire_within(db, LOCK_WAIT)?;
    let mut conn = fsx_storage::open(db, Access::ReadWrite)?;
    fsx_storage::identify(&conn, &cfg.world)?;
    crate::arm_offline(&cfg);
    // Seeding the configured policy and the grant share one transaction:
    // a refused grant, such as an unknown character, writes nothing.
    let now = unix_now();
    let (status, granted) = fsx_storage::offline::grant(&mut conn, |tx| {
        let status = group_seed::seed_in(tx, &cfg.policy, now)?;
        let granted = group_seed::grant_in(tx, &character, &group, grade, reason, &operator, now)?;
        Ok(((status, granted), granted.changed))
    })?;
    let policy = applied(&status);
    log::event(
        "groups.granted",
        json!({"characterId": character.as_str(), "groupId": group.as_str(),
               "grade": grade.get(), "changed": granted.changed}),
    );
    Ok(json!({
        "ok": true,
        "operator": operator.as_str(),
        "granted": {
            "characterId": character.as_str(),
            "groupId": group.as_str(),
            "grade": grade.get(),
            "previousGrade": granted.previous.map(Grade::get),
            "changed": granted.changed,
        },
        "groups": policy,
    }))
}
