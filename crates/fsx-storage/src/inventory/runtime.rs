// SPDX-License-Identifier: GPL-3.0-only
//! Runtime stashes in SQLite: `stash.define` and `stash.remove`,
//! resource-level, by the receipt algorithm.
//!
//! A runtime stash is a row of `stashes` naming its defining resource,
//! shared, with an optional group policy or one owning character, and its
//! one container, opened at the first definition. A redefinition by the
//! same resource changes the label, limits and owner (the owner only while
//! it is empty, the limits only while what it holds fits) and brings back a
//! removed one; a removal marks it removed and needs it empty. Each commit
//! journals one `stash_changes` row.

use crate::cached::Cached;
use crate::identity::{Entry, SqliteStorage, commit, expect_one, integrity, receipt, record};
use crate::money::{Begun, begin};
use crate::tx::Transaction;
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::Scope;
use fsx_domain::containers::StashId;
use fsx_domain::groups::{Grade, GroupId};
use fsx_domain::shop::Requirement;
use fsx_domain::stashes::{
    DEFINE_VERSION, DefineStash, REMOVE_VERSION, RemoveStash, RuntimeOwner, StashFacts,
};
use fsx_types::{CharacterId, EraId, ErrorCode};
use rusqlite::{Connection, OptionalExtension, params};

fn disabled() -> Refusal {
    Refusal::new(ErrorCode::Unsupported, "inventory is not enabled")
}

fn corrupt(what: &str) -> Fault {
    Fault::Integrity(format!("stored stash has an invalid {what}"))
}

/// The defining resource of a live runtime stash.
pub(crate) fn owner(conn: &Connection, stash: &StashId) -> Result<Option<String>, Fault> {
    conn.query_row_cached(
        "SELECT resource FROM stashes WHERE stash_id = ?1 AND removed_at IS NULL \
         AND resource IS NOT NULL",
        [stash.as_str()],
        |r| r.get(0),
    )
    .optional()
    .map_err(integrity)
}

/// The stored stash `stash` as a definition decides on it, checking its
/// containers against `limits`.
fn facts(
    conn: &Connection,
    stash: &StashId,
    slots: u32,
    mass: u32,
) -> Result<Option<StashFacts>, Fault> {
    type Raw = (
        Option<String>,
        bool,
        Option<String>,
        Option<String>,
        Option<i64>,
        i64,
    );
    let row: Option<Raw> = conn
        .query_row_cached(
            "SELECT resource, removed_at IS NOT NULL, owner_character, group_id, min_grade, on_duty \
             FROM stashes WHERE stash_id = ?1",
            [stash.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .optional()
        .map_err(integrity)?;
    let Some((resource, removed, character, group, min, duty)) = row else {
        return Ok(None);
    };
    let owner = match (character, group, min) {
        (Some(c), None, None) => {
            RuntimeOwner::Character(CharacterId::parse(&c).map_err(|_| corrupt("owner"))?)
        }
        (None, Some(g), Some(n)) => RuntimeOwner::Group(Requirement {
            group: GroupId::parse(&g).map_err(|_| corrupt("group"))?,
            min_grade: u32::try_from(n)
                .ok()
                .and_then(|n| Grade::new(n).ok())
                .ok_or_else(|| corrupt("grade"))?,
            on_duty: duty == 1,
        }),
        (None, None, None) => RuntimeOwner::None,
        _ => return Err(corrupt("owner")),
    };
    let (holds, fits): (bool, bool) = conn
        .query_row_cached(
            concat!(
                "SELECT \
                 EXISTS (SELECT 1 FROM item_stacks s WHERE s.container_id IN (",
                super::stash_containers!(),
                ")), \
                 NOT EXISTS (SELECT 1 FROM containers c WHERE c.container_id IN (",
                super::stash_containers!(),
                ") AND ( \
                   EXISTS (SELECT 1 FROM item_stacks s WHERE s.container_id = c.container_id AND s.slot > ?2) \
                   OR (SELECT coalesce(sum(s.quantity * d.mass_g), 0) FROM item_stacks s \
                       JOIN item_definitions d ON d.item_id = s.item_id \
                       WHERE s.container_id = c.container_id) > ?3))"
            ),
            params![stash.as_str(), slots, mass],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(integrity)?;
    Ok(Some(StashFacts {
        resource,
        removed,
        holds_items: holds,
        owner,
        fits,
    }))
}

fn live(conn: &Connection, resource: &str) -> Result<u32, Fault> {
    let n: i64 = conn
        .query_row_cached(
            "SELECT count(*) FROM stashes WHERE resource = ?1 AND removed_at IS NULL",
            [resource],
            |r| r.get(0),
        )
        .map_err(integrity)?;
    u32::try_from(n).map_err(|_| corrupt("count"))
}

fn journal(
    tx: &Transaction<'_>,
    key_id: i64,
    stash: &StashId,
    action: &str,
    now: i64,
) -> Result<(), Fault> {
    expect_one(tx.execute_cached(
        "INSERT INTO stash_changes (key_id, stash_id, action, at) VALUES (?1, ?2, ?3, ?4)",
        params![key_id, stash.as_str(), action, now],
    ))
}

/// Durable `stash.define`.
pub(crate) fn define(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &DefineStash,
    limit: u32,
    now: i64,
) -> Result<Answer, Fault> {
    if !s.modules().inventory {
        return Ok(Err(disabled()));
    }
    let intent = input.intent();
    let tx = match begin(s, scope, era, &intent)? {
        Begun::Fresh { tx } => tx,
        Begun::Answered(a) => return Ok(a),
    };
    if let RuntimeOwner::Character(c) = &input.owner
        && !super::grants::active(&tx, c)?
    {
        return Ok(Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "the owner is not an active character",
        )));
    }
    let resource = scope.resource.as_str();
    let (slots, mass) = (input.limits.slot_limit(), input.limits.mass_limit_g());
    let stored = facts(&tx, &input.stash, slots, mass)?;
    let planned = input.plan(resource, stored.as_ref(), live(&tx, resource)?, limit);
    let entry = |status, reason, result| Entry {
        command: "stash.define",
        version: DEFINE_VERSION,
        intent: Some(&intent),
        status,
        reason,
        result,
        subject: Some(input.stash.as_str()),
    };
    let row = match planned {
        Err(reason) => record(
            &tx,
            scope,
            era,
            &entry(Status::Declined, Some(reason), None),
            now,
        )?,
        Ok(()) => {
            let (character, group, min, duty) = match &input.owner {
                RuntimeOwner::None => (None, None, None, 0),
                RuntimeOwner::Character(c) => (Some(c.as_str()), None, None, 0),
                RuntimeOwner::Group(r) => (
                    None,
                    Some(r.group.as_str()),
                    Some(r.min_grade.get()),
                    i64::from(r.on_duty),
                ),
            };
            let label = input.label.as_str();
            let id = input.stash.as_str();
            if stored.is_none() {
                expect_one(tx.execute_cached(
                    "INSERT INTO stashes (stash_id, label, owner, slot_limit, mass_limit_g, group_id, \
                     min_grade, on_duty, defined_at, resource, owner_character) \
                     VALUES (?1, ?2, 'shared', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![id, label, slots, mass, group, min, duty, now, resource, character],
                ))?;
                expect_one(tx.execute_cached(
                    "INSERT INTO containers (kind, stash_id, slot_limit, mass_limit_g, \
                     opening_version, version, created_at) VALUES ('stash', ?1, ?2, ?3, 1, 1, ?4)",
                    params![id, slots, mass, now],
                ))?;
            } else {
                // The owner changes in one statement: the checks see the
                // whole new policy.
                expect_one(tx.execute_cached(
                    "UPDATE stashes SET label = ?2, slot_limit = ?3, mass_limit_g = ?4, \
                     owner_character = ?5, group_id = ?6, min_grade = ?7, on_duty = ?8, \
                     defined_at = ?9, removed_at = NULL WHERE stash_id = ?1",
                    params![id, label, slots, mass, character, group, min, duty, now],
                ))?;
                tx.execute_cached(
                    concat!(
                        "UPDATE containers SET slot_limit = ?2, mass_limit_g = ?3 \
                         WHERE container_id IN (",
                        super::stash_containers!(),
                        ") AND (slot_limit <> ?2 OR mass_limit_g <> ?3)"
                    ),
                    params![id, slots, mass],
                )
                .map_err(integrity)?;
            }
            let result = serde_json::json!({
                "stashId": id,
                "slotLimit": slots,
                "massLimitG": mass,
                "defined": stored.is_none(),
            })
            .to_string();
            let row = record(
                &tx,
                scope,
                era,
                &entry(Status::Committed, None, Some(&result)),
                now,
            )?;
            journal(&tx, row.key_id, &input.stash, "define", now)?;
            row
        }
    };
    commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}

/// Durable `stash.remove`.
pub(crate) fn remove(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &RemoveStash,
    now: i64,
) -> Result<Answer, Fault> {
    if !s.modules().inventory {
        return Ok(Err(disabled()));
    }
    let intent = input.intent();
    let tx = match begin(s, scope, era, &intent)? {
        Begun::Fresh { tx } => tx,
        Begun::Answered(a) => return Ok(a),
    };
    let Some(stored) = facts(&tx, &input.stash, 1, 1)? else {
        return Ok(Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "unknown stash",
        )));
    };
    let entry = |status, reason, result| Entry {
        command: "stash.remove",
        version: REMOVE_VERSION,
        intent: Some(&intent),
        status,
        reason,
        result,
        subject: Some(input.stash.as_str()),
    };
    let row = match input.plan(scope.resource.as_str(), &stored) {
        Err(reason) => record(
            &tx,
            scope,
            era,
            &entry(Status::Declined, Some(reason), None),
            now,
        )?,
        Ok(()) => {
            expect_one(tx.execute_cached(
                "UPDATE stashes SET removed_at = ?2 WHERE stash_id = ?1",
                params![input.stash.as_str(), now],
            ))?;
            let result =
                serde_json::json!({"stashId": input.stash.as_str(), "removed": true}).to_string();
            let row = record(
                &tx,
                scope,
                era,
                &entry(Status::Committed, None, Some(&result)),
                now,
            )?;
            journal(&tx, row.key_id, &input.stash, "remove", now)?;
            row
        }
    };
    commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}

/// Independent checks for `fsx-server reconcile`.
pub(crate) const CHECKS: &[(&str, &str)] = &[
    (
        // A runtime stash's state follows its latest journal row, which a
        // committed receipt of the defining resource wrote.
        "runtimeStashesMatchTheirJournal",
        "SELECT t.stash_id FROM stashes t WHERE t.resource IS NOT NULL AND ( \
           (SELECT c.action FROM stash_changes c WHERE c.stash_id = t.stash_id \
            ORDER BY c.change_id DESC LIMIT 1) IS NOT \
             CASE WHEN t.removed_at IS NULL THEN 'define' ELSE 'remove' END \
           OR EXISTS (SELECT 1 FROM stash_changes c JOIN operation_keys k ON k.key_id = c.key_id \
             LEFT JOIN operation_receipts r ON r.key_id = c.key_id \
             WHERE c.stash_id = t.stash_id AND (r.status IS NOT 'committed' \
               OR k.actor_id IS NOT 'resource:' || t.resource \
               OR r.command IS NOT CASE c.action WHEN 'define' THEN 'stash.define' \
                 ELSE 'stash.remove' END))) \
         UNION ALL SELECT c.stash_id FROM stash_changes c JOIN stashes t ON t.stash_id = c.stash_id \
         WHERE t.resource IS NULL \
         ORDER BY 1",
    ),
    (
        // A runtime stash is shared, has its one container, and a removed
        // one is empty.
        "runtimeStashesAreWhole",
        "SELECT t.stash_id FROM stashes t WHERE t.resource IS NOT NULL AND ( \
           t.owner <> 'shared' \
           OR (SELECT count(*) FROM containers c WHERE c.kind = 'stash' AND c.stash_id = t.stash_id \
               AND c.character_id IS NULL) <> 1 \
           OR (t.removed_at IS NOT NULL AND EXISTS (SELECT 1 FROM item_stacks s \
               JOIN containers c ON c.container_id = s.container_id WHERE c.stash_id = t.stash_id))) \
         ORDER BY t.stash_id",
    ),
];
