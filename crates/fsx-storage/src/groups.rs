// SPDX-License-Identifier: GPL-3.0-only
//! Durable group commands on the ordered operation algorithm: receipt lookup
//! first, era check, facts read inside the transaction, the domain decision,
//! one sequence per new terminal outcome, audit and journal, commit once.
//!
//! The actor is always the ready character of the receipt scope. The same
//! rules apply whether the target is online or not; the executor adjusts an
//! online target's live view after commit.
//!
//! Group types: each definition has a type, whose rules cap the memberships a
//! character holds in its groups and may allow one primary group. A character
//! holds at most one primary per type; setting one replaces the previous
//! primary of that type, and both changes are journalled. Staff changes and
//! member pages are in `groups_ext.rs`.

use crate::cached::Cached;
use crate::identity::{
    Entry, SqliteStorage, commit, expect_one, find, integrity, outside_era, receipt, record,
};
use crate::tx::Transaction;
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::{GroupState, Membership, Scope};
use fsx_domain::group_policy::GroupDef;
use fsx_domain::groups::{
    AssignGroup, Change, Facts, GROUPS_VERSION, Grade, GroupId, GroupType, Label, PrimaryChange,
    RemoveGroup, SetPrimary, TypeRules,
};
use fsx_types::{EraId, ErrorCode, ReceiptReason};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeMap;

pub(crate) fn disabled() -> Refusal {
    Refusal::new(ErrorCode::Unsupported, "groups are not enabled")
}

pub(crate) fn bad(what: &str) -> Fault {
    Fault::Integrity(format!("stored {what} is invalid"))
}

pub(crate) fn grade_from(n: i64) -> Option<Grade> {
    u32::try_from(n).ok().and_then(|n| Grade::new(n).ok())
}

/// One membership row: group, grade, labels, type, manager grade, duty.
type MembershipRow = (String, i64, String, String, String, Option<i64>, bool);

/// A stored manager grade, `None` when no grade manages the group.
fn manager_from(n: Option<i64>) -> Result<Option<Grade>, Fault> {
    n.map(|n| grade_from(n).ok_or_else(|| bad("manager grade")))
        .transpose()
}

/// The character's memberships in group order and its primary groups.
pub(crate) fn read_state(conn: &Connection, character: &str) -> Result<GroupState, Fault> {
    let mut stmt = conn
        .prepare_cached(concat!(
            "SELECT m.group_id, m.grade, d.label, g.label, d.group_type, ",
            crate::unmanaged::column!(),
            ", d.default_duty FROM character_groups m \
             JOIN group_definitions d ON d.group_id = m.group_id \
             JOIN group_grades g ON g.group_id = m.group_id AND g.grade = m.grade \
             WHERE m.character_id = ?1 ORDER BY m.group_id"
        ))
        .map_err(integrity)?;
    let rows: Vec<MembershipRow> = stmt
        .query_map([character], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })
        .map_err(integrity)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(integrity)?;
    let memberships = rows
        .into_iter()
        .map(|(group, grade, label, grade_label, kind, manager, duty)| {
            Ok(Membership {
                group: GroupId::parse(&group).map_err(|_| bad("group ID"))?,
                grade: grade_from(grade).ok_or_else(|| bad("grade"))?,
                label: Label::parse(&label).map_err(|_| bad("group label"))?,
                grade_label: Label::parse(&grade_label).map_err(|_| bad("grade label"))?,
                kind: GroupType::parse(&kind).map_err(|_| bad("group type"))?,
                manager_min_grade: manager_from(manager)?,
                default_duty: duty,
            })
        })
        .collect::<Result<Vec<_>, Fault>>()?;
    let primaries = primaries_of(conn, character)?;
    for (kind, group) in &primaries {
        if !memberships
            .iter()
            .any(|m| &m.group == group && &m.kind == kind)
        {
            return Err(Fault::Integrity(
                "primary group is not a membership of its type".into(),
            ));
        }
    }
    Ok(GroupState {
        memberships,
        primaries,
    })
}

fn primaries_of(conn: &Connection, character: &str) -> Result<BTreeMap<GroupType, GroupId>, Fault> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT group_type, group_id FROM character_primary_groups WHERE character_id = ?1",
        )
        .map_err(integrity)?;
    let rows = stmt
        .query_map([character], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(integrity)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(integrity)?;
    rows.into_iter()
        .map(|(kind, group)| {
            Ok((
                GroupType::parse(&kind).map_err(|_| bad("primary type"))?,
                GroupId::parse(&group).map_err(|_| bad("primary group"))?,
            ))
        })
        .collect()
}

/// The character's primary group of `kind`, if any.
pub(crate) fn primary_of(
    conn: &Connection,
    character: &str,
    kind: &GroupType,
) -> Result<Option<GroupId>, Fault> {
    let id: Option<String> = conn
        .query_row_cached(
            "SELECT group_id FROM character_primary_groups \
             WHERE character_id = ?1 AND group_type = ?2",
            params![character, kind.as_str()],
            |r| r.get(0),
        )
        .optional()
        .map_err(integrity)?;
    id.map(|g| GroupId::parse(&g).map_err(|_| bad("primary group")))
        .transpose()
}

/// The stored rules of `kind`, or the defaults for a type without a row.
pub(crate) fn rules_of(conn: &Connection, kind: &GroupType) -> Result<TypeRules, Fault> {
    let row: Option<(i64, bool)> = conn
        .query_row_cached(
            "SELECT max_memberships, primary_allowed FROM group_types WHERE group_type = ?1",
            [kind.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(integrity)?;
    match row {
        None => Ok(TypeRules::default()),
        Some((max, primary)) => u32::try_from(max)
            .ok()
            .and_then(|m| TypeRules::new(m, primary).ok())
            .ok_or_else(|| bad("type rules")),
    }
}

/// How many groups of `kind` the character belongs to.
pub(crate) fn type_memberships(
    conn: &Connection,
    character: &str,
    kind: &GroupType,
) -> Result<usize, Fault> {
    conn.query_row_cached(
        "SELECT count(*) FROM character_groups m JOIN group_definitions d \
         ON d.group_id = m.group_id WHERE m.character_id = ?1 AND d.group_type = ?2",
        params![character, kind.as_str()],
        |r| r.get::<_, i64>(0),
    )
    .map_err(integrity)
    .and_then(|n| usize::try_from(n).map_err(|_| bad("membership count")))
}

/// The facts of a management decision on `target` in `group`, with the
/// actor's grade when there is a manager actor.
pub(crate) fn facts<'a>(
    conn: &Connection,
    def: Option<&'a GroupDef>,
    actor: Option<&str>,
    target: &str,
    group: &GroupId,
) -> Result<Facts<'a>, Fault> {
    let (rules, of_type) = match def {
        Some(d) => (
            rules_of(conn, &d.kind)?,
            type_memberships(conn, target, &d.kind)?,
        ),
        None => (TypeRules::default(), 0),
    };
    Ok(Facts {
        definition: def,
        actor_grade: actor
            .map(|a| grade_of(conn, a, group))
            .transpose()?
            .flatten(),
        is_self: actor == Some(target),
        target_active: active(conn, target)?,
        target_grade: grade_of(conn, target, group)?,
        target_memberships: memberships(conn, target)?,
        target_type_memberships: of_type,
        rules,
    })
}

/// Make `group` (of type `kind`) the character's primary of that type,
/// journalling the previous primary of the type as cleared first.
pub(crate) fn set_primary_row(
    tx: &Transaction<'_>,
    link: Link<'_>,
    character: &str,
    kind: &GroupType,
    group: &GroupId,
    current: Option<&GroupId>,
) -> Result<(), Fault> {
    if let Some(old) = current {
        journal(tx, link, character, old, "primary_cleared", (None, None))?;
    }
    expect_one(tx.execute_cached(
        "INSERT INTO character_primary_groups (character_id, group_type, group_id) \
         VALUES (?1, ?2, ?3) ON CONFLICT (character_id, group_type) \
         DO UPDATE SET group_id = excluded.group_id",
        params![character, kind.as_str(), group.as_str()],
    ))?;
    journal(tx, link, character, group, "primary_set", (None, None))
}

pub(crate) fn grade_of(
    conn: &Connection,
    character: &str,
    group: &GroupId,
) -> Result<Option<Grade>, Fault> {
    let grade: Option<i64> = conn
        .query_row_cached(
            "SELECT grade FROM character_groups WHERE character_id = ?1 AND group_id = ?2",
            params![character, group.as_str()],
            |r| r.get(0),
        )
        .optional()
        .map_err(integrity)?;
    grade
        .map(|g| grade_from(g).ok_or_else(|| bad("grade")))
        .transpose()
}

pub(crate) fn memberships(conn: &Connection, character: &str) -> Result<usize, Fault> {
    conn.query_row_cached(
        "SELECT count(*) FROM character_groups WHERE character_id = ?1",
        [character],
        |r| r.get::<_, i64>(0),
    )
    .map_err(integrity)
    .and_then(|n| usize::try_from(n).map_err(|_| bad("membership count")))
}

pub(crate) fn active(conn: &Connection, character: &str) -> Result<bool, Fault> {
    conn.query_row_cached(
        "SELECT count(*) FROM characters WHERE character_id = ?1 AND status = 'active'",
        [character],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n == 1)
    .map_err(integrity)
}

/// The stored definition of `group`, or None if it is not defined.
pub(crate) fn definition(conn: &Connection, group: &GroupId) -> Result<Option<GroupDef>, Fault> {
    let head: Option<(String, Option<i64>, String, bool)> = conn
        .query_row_cached(
            concat!(
                "SELECT d.label, ",
                crate::unmanaged::column!(),
                ", d.group_type, d.default_duty FROM group_definitions d WHERE d.group_id = ?1"
            ),
            [group.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(integrity)?;
    let Some((label, manager, kind, duty)) = head else {
        return Ok(None);
    };
    let kind = GroupType::parse(&kind).map_err(|_| bad("group type"))?;
    let mut stmt = conn
        .prepare_cached("SELECT grade, label FROM group_grades WHERE group_id = ?1")
        .map_err(integrity)?;
    let grades = stmt
        .query_map([group.as_str()], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(integrity)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(integrity)?
        .into_iter()
        .map(|(n, l)| {
            let n = u32::try_from(n).map_err(|_| bad("grade"))?;
            Ok((n, Label::parse(&l).map_err(|_| bad("grade label"))?))
        })
        .collect::<Result<Vec<_>, Fault>>()?;
    GroupDef::new(
        group.clone(),
        Label::parse(&label).map_err(|_| bad("group label"))?,
        manager_from(manager)?,
        grades,
    )
    .map(|d| Some(d.typed(kind, duty)))
    .map_err(|_| bad("group definition"))
}

/// The scoped key's stored outcome, or a conflict for a different intent.
pub(crate) fn replay(
    tx: &Transaction<'_>,
    scope: &Scope,
    intent: &str,
) -> Result<Option<Answer>, Fault> {
    let Some(row) = find(tx, scope)? else {
        return Ok(None);
    };
    if row.status == "cancelled" || row.intent.as_deref() == Some(intent) {
        return Ok(Some(Ok(receipt(&scope.operation, &row)?)));
    }
    Ok(Some(Err(Refusal::new(
        ErrorCode::IdConflict,
        "operation ID reused with different input",
    ))))
}

/// The ready character behind the scope. Anything else is a core bug.
fn actor_of<'a>(tx: &Transaction<'_>, scope: &'a Scope) -> Result<&'a str, Fault> {
    if scope.actor.kind() != "character" || !active(tx, scope.actor.id())? {
        return Err(Fault::Integrity(
            "a groups command without a ready character".into(),
        ));
    }
    Ok(scope.actor.id())
}

/// Append one journal entry linked to the audit event of `sequence`, or to
/// `event` when given (an offline grant has no sequence).
pub(crate) fn journal(
    tx: &Transaction<'_>,
    link: Link,
    character: &str,
    group: &GroupId,
    change: &str,
    grades: (Option<Grade>, Option<Grade>),
) -> Result<(), Fault> {
    let (old, new) = (grades.0.map(Grade::get), grades.1.map(Grade::get));
    let changed = match link {
        Link::Sequence(seq) => tx.execute_cached(
            "INSERT INTO group_changes (event_id, character_id, group_id, change, old_grade, new_grade) \
             VALUES ((SELECT event_id FROM audit_events WHERE sequence = ?1), ?2, ?3, ?4, ?5, ?6)",
            params![seq, character, group.as_str(), change, old, new],
        ),
        Link::Staff { sequence, reason } => tx.execute_cached(
            "INSERT INTO group_changes (event_id, character_id, group_id, change, old_grade, new_grade, reason) \
             VALUES ((SELECT event_id FROM audit_events WHERE sequence = ?1), ?2, ?3, ?4, ?5, ?6, ?7)",
            params![sequence, character, group.as_str(), change, old, new, reason],
        ),
        Link::Offline { event, reason } => tx.execute_cached(
            "INSERT INTO group_changes (event_id, character_id, group_id, change, old_grade, new_grade, reason) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![event, character, group.as_str(), change, old, new, reason],
        ),
    };
    expect_one(changed)
}

/// What a journal entry links to.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Link<'a> {
    Sequence(i64),
    /// A staff change's receipt, with its reason.
    Staff {
        sequence: i64,
        reason: &'a str,
    },
    Offline {
        event: i64,
        reason: &'a str,
    },
}

/// Apply a membership change for `character` in `group`.
pub(crate) fn apply(
    tx: &Transaction<'_>,
    link: Link<'_>,
    character: &str,
    group: &GroupId,
    change: Change,
) -> Result<(), Fault> {
    match change {
        Change::Keep(_) => Ok(()),
        Change::Join(g) => {
            expect_one(tx.execute_cached(
                "INSERT INTO character_groups (character_id, group_id, grade) VALUES (?1, ?2, ?3)",
                params![character, group.as_str(), g.get()],
            ))?;
            journal(tx, link, character, group, "joined", (None, Some(g)))
        }
        Change::Regrade { from, to } => {
            expect_one(tx.execute_cached(
                "UPDATE character_groups SET grade = ?3 \
                 WHERE character_id = ?1 AND group_id = ?2 AND grade = ?4",
                params![character, group.as_str(), to.get(), from.get()],
            ))?;
            journal(
                tx,
                link,
                character,
                group,
                "regraded",
                (Some(from), Some(to)),
            )
        }
        Change::Leave(g) => {
            // A primary group must reference a membership: clear it first.
            let cleared = tx
                .execute_cached(
                    "DELETE FROM character_primary_groups WHERE character_id = ?1 AND group_id = ?2",
                    params![character, group.as_str()],
                )
                .map_err(integrity)?;
            expect_one(tx.execute_cached(
                "DELETE FROM character_groups WHERE character_id = ?1 AND group_id = ?2 AND grade = ?3",
                params![character, group.as_str(), g.get()],
            ))?;
            journal(tx, link, character, group, "left", (Some(g), None))?;
            match cleared {
                0 => Ok(()),
                1 => journal(tx, link, character, group, "primary_cleared", (None, None)),
                n => Err(Fault::Integrity(format!("cleared {n} primary groups"))),
            }
        }
    }
}

pub(crate) fn entry<'a>(
    command: &'a str,
    intent: &'a str,
    outcome: Result<&'a str, ReceiptReason>,
    subject: &'a str,
) -> Entry<'a> {
    match outcome {
        Ok(result) => Entry {
            command,
            version: GROUPS_VERSION,
            intent: Some(intent),
            status: Status::Committed,
            reason: None,
            result: Some(result),
            subject: Some(subject),
        },
        Err(reason) => Entry {
            command,
            version: GROUPS_VERSION,
            intent: Some(intent),
            status: Status::Declined,
            reason: Some(reason),
            result: None,
            subject: Some(subject),
        },
    }
}

/// Which management command, with its input.
enum Manage<'a> {
    Assign(&'a AssignGroup),
    Remove(&'a RemoveGroup),
}

/// `groups.assign` and `groups.remove`: one transaction each.
fn manage(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: Manage<'_>,
    now: i64,
) -> Result<Answer, Fault> {
    if !s.modules.groups {
        return Ok(Err(disabled()));
    }
    let (command, intent, target, group) = match &input {
        Manage::Assign(i) => ("groups.assign", i.intent(), &i.target, &i.group),
        Manage::Remove(i) => ("groups.remove", i.intent(), &i.target, &i.group),
    };
    let low = s.low_space();
    let tx = match s.begin()? {
        Ok(tx) => tx,
        Err(r) => return Ok(Err(r)),
    };
    if let Some(answer) = replay(&tx, scope, &intent)? {
        return Ok(answer);
    }
    if scope.operation.era() != *era {
        return Ok(Err(outside_era()));
    }
    if let Some(r) = low {
        return Ok(Err(r));
    }
    let actor = actor_of(&tx, scope)?;
    let target = target.as_str();
    let def = definition(&tx, group)?;
    let facts = facts(&tx, def.as_ref(), Some(actor), target, group)?;
    let decision = match &input {
        Manage::Assign(i) => i.decide(&facts),
        Manage::Remove(i) => i.decide(&facts),
    };
    let row = match decision {
        Err(reason) => record(
            &tx,
            scope,
            era,
            &entry(command, &intent, Err(reason), target),
            now,
        )?,
        Ok(change) => {
            let result = change_result(target, group, change);
            let row = record(
                &tx,
                scope,
                era,
                &entry(command, &intent, Ok(&result), target),
                now,
            )?;
            apply(&tx, Link::Sequence(row.sequence), target, group, change)?;
            row
        }
    };
    commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}

/// The committed result of a membership change.
pub(crate) fn change_result(target: &str, group: &GroupId, change: Change) -> String {
    match change {
        Change::Leave(_) => serde_json::json!({
            "characterId": target, "groupId": group.as_str(), "removed": true,
        }),
        Change::Join(g) | Change::Keep(g) | Change::Regrade { to: g, .. } => serde_json::json!({
            "characterId": target, "groupId": group.as_str(), "grade": g.get(),
        }),
    }
    .to_string()
}

pub(crate) fn state(
    s: &mut SqliteStorage,
    character: &str,
) -> Result<Result<GroupState, Refusal>, Fault> {
    if !s.modules.groups {
        return Ok(Err(disabled()));
    }
    read_state(&s.conn, character).map(Ok)
}

pub(crate) fn assign(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &AssignGroup,
    now: i64,
) -> Result<Answer, Fault> {
    manage(s, scope, era, Manage::Assign(input), now)
}

pub(crate) fn remove(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &RemoveGroup,
    now: i64,
) -> Result<Answer, Fault> {
    manage(s, scope, era, Manage::Remove(input), now)
}

/// `groups.setPrimary`: one of the actor's own memberships.
pub(crate) fn set_primary(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &SetPrimary,
    now: i64,
) -> Result<Answer, Fault> {
    if !s.modules.groups {
        return Ok(Err(disabled()));
    }
    let command = "groups.setPrimary";
    let intent = input.intent();
    let low = s.low_space();
    let tx = match s.begin()? {
        Ok(tx) => tx,
        Err(r) => return Ok(Err(r)),
    };
    if let Some(answer) = replay(&tx, scope, &intent)? {
        return Ok(answer);
    }
    if scope.operation.era() != *era {
        return Ok(Err(outside_era()));
    }
    if let Some(r) = low {
        return Ok(Err(r));
    }
    let actor = actor_of(&tx, scope)?;
    let grade = grade_of(&tx, actor, &input.group)?;
    let kind = definition(&tx, &input.group)?.map(|d| d.kind);
    let (current, allowed) = match &kind {
        Some(k) => (primary_of(&tx, actor, k)?, rules_of(&tx, k)?.primary),
        None => (None, false),
    };
    let row = match input.decide(grade, current.as_ref(), allowed) {
        Err(reason) => record(
            &tx,
            scope,
            era,
            &entry(command, &intent, Err(reason), actor),
            now,
        )?,
        Ok(change) => {
            let g = match change {
                PrimaryChange::Set(g) | PrimaryChange::Keep(g) => g,
            };
            let result = serde_json::json!({
                "characterId": actor, "groupId": input.group.as_str(), "grade": g.get(),
            })
            .to_string();
            let row = record(
                &tx,
                scope,
                era,
                &entry(command, &intent, Ok(&result), actor),
                now,
            )?;
            if let (PrimaryChange::Set(_), Some(kind)) = (change, &kind) {
                set_primary_row(
                    &tx,
                    Link::Sequence(row.sequence),
                    actor,
                    kind,
                    &input.group,
                    current.as_ref(),
                )?;
            }
            row
        }
    };
    commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}
