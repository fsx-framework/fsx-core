// SPDX-License-Identifier: GPL-3.0-only
//! Group definitions seeded from configuration through versioned records,
//! and the offline supervisor grant.
//!
//! Seeding runs under the world lock at `init`, `migrate --apply` and
//! `serve` startup. It compares the configured policy with the stored one;
//! any difference becomes one new policy revision, applied in one
//! transaction with an audit event. A change that would drop a grade or a
//! group that still has members is refused with a specific reason and
//! writes nothing: such a change needs a migration that reassigns every
//! affected member first.
//!
//! Group types are seeded the same way. A primary group whose group changed
//! type moves to the new type; one that the new type does not allow, or that
//! meets another primary of that type, is cleared and journalled with the
//! revision as its reason, so no primary is stranded.

use crate::StorageError;
use crate::groups::{
    Link, active, apply, definition, grade_from, grade_of, journal, memberships, rules_of,
    type_memberships,
};
use crate::tx::Transaction;
use fsx_domain::group_policy::{GroupDef, Occupancy, Policy, PolicyChange, plan};
use fsx_domain::groups::{Change, Grade, GroupId, GroupType, Label, MAX_MEMBERSHIPS, TypeRules};
use fsx_types::{CharacterId, OperatorName};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeMap;

/// Most characters in an offline grant reason.
pub const MAX_REASON: usize = 200;

/// The stored policy after seeding or verification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyStatus {
    /// The latest revision, or None while no policy was ever applied.
    pub revision: Option<i64>,
    /// SHA-256 of the configured policy's canonical text.
    pub digest: String,
    /// Whether seeding wrote (or, when verifying, would write) a revision.
    pub changed: bool,
}

fn failed(context: &str) -> impl Fn(rusqlite::Error) -> StorageError + '_ {
    move |e| StorageError::failed(context, e)
}

fn invalid(what: &str) -> StorageError {
    StorageError::Failed(format!("stored group {what} is invalid"))
}

fn digest(policy: &Policy) -> String {
    ring::digest::digest(&ring::digest::SHA256, policy.canonical().as_bytes())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The policy the world holds now. A group that no grade manages reads as
/// managed by its highest grade ([`GroupDef::stored_manager`]).
fn stored(conn: &Connection) -> Result<Policy, StorageError> {
    let read = failed("group definitions");
    let mut grades: BTreeMap<String, Vec<(u32, Label)>> = BTreeMap::new();
    let mut stmt = conn
        .prepare("SELECT group_id, grade, label FROM group_grades ORDER BY group_id, grade")
        .map_err(&read)?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(&read)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(&read)?;
    for (group, n, label) in rows {
        let n = u32::try_from(n).map_err(|_| invalid("grade"))?;
        let label = Label::parse(&label).map_err(|_| invalid("grade label"))?;
        grades.entry(group).or_default().push((n, label));
    }
    let mut stmt = conn
        .prepare(
            "SELECT group_id, label, manager_min_grade, group_type, default_duty \
             FROM group_definitions",
        )
        .map_err(&read)?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, bool>(4)?,
            ))
        })
        .map_err(&read)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(&read)?;
    let mut defs = Vec::with_capacity(rows.len());
    for (group, label, manager, kind, duty) in rows {
        let def = GroupDef::new(
            GroupId::parse(&group).map_err(|_| invalid("ID"))?,
            Label::parse(&label).map_err(|_| invalid("label"))?,
            grade_from(manager).ok_or_else(|| invalid("manager grade"))?,
            grades.remove(&group).unwrap_or_default(),
        )
        .map_err(|_| invalid("definition"))?
        .typed(GroupType::parse(&kind).map_err(|_| invalid("type"))?, duty);
        defs.push(def);
    }
    if !grades.is_empty() {
        return Err(invalid("grade without a definition"));
    }
    let mut stmt = conn
        .prepare("SELECT group_type, max_memberships, primary_allowed FROM group_types")
        .map_err(&read)?;
    let types = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, bool>(2)?,
            ))
        })
        .map_err(&read)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(&read)?
        .into_iter()
        .map(|(kind, max, primary)| {
            let kind = GroupType::parse(&kind).map_err(|_| invalid("type"))?;
            let rules = u32::try_from(max)
                .ok()
                .and_then(|m| TypeRules::new(m, primary).ok())
                .ok_or_else(|| invalid("type rules"))?;
            Ok((kind, rules))
        })
        .collect::<Result<BTreeMap<_, _>, StorageError>>()?;
    Ok(Policy::new(defs)
        .map_err(|_| invalid("definition"))?
        .with_types(types))
}

fn occupancy(conn: &Connection) -> Result<Occupancy, StorageError> {
    let read = failed("group membership");
    let mut stmt = conn
        .prepare("SELECT group_id, grade, count(*) FROM character_groups GROUP BY group_id, grade")
        .map_err(&read)?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .map_err(&read)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(&read)?;
    rows.into_iter()
        .map(|(group, grade, n)| {
            Ok((
                (
                    GroupId::parse(&group).map_err(|_| invalid("membership"))?,
                    grade_from(grade).ok_or_else(|| invalid("membership grade"))?,
                ),
                u64::try_from(n).map_err(|_| invalid("membership count"))?,
            ))
        })
        .collect()
}

fn latest(conn: &Connection) -> Result<Option<i64>, StorageError> {
    conn.query_row(
        "SELECT max(revision) FROM group_policy_revisions",
        [],
        |r| r.get(0),
    )
    .map_err(failed("group policy revision"))
}

/// The changes seeding would make, or the refusal it would give.
fn changes(conn: &Connection, wanted: &Policy) -> Result<Vec<PolicyChange>, StorageError> {
    plan(&stored(conn)?, wanted, &occupancy(conn)?)
        .map_err(|r| StorageError::Refused(r.to_string()))
}

fn latest_digest(conn: &Connection) -> Result<Option<String>, StorageError> {
    conn.query_row(
        "SELECT digest FROM group_policy_revisions ORDER BY revision DESC LIMIT 1",
        [],
        |r| r.get(0),
    )
    .optional()
    .map_err(failed("group policy digest"))
}

/// Whether `wanted` is a new revision: it changes a row, or only which
/// groups no grade manages, which the digest alone records.
fn differs(
    conn: &Connection,
    pending: &[PolicyChange],
    wanted: &str,
) -> Result<bool, StorageError> {
    Ok(!pending.is_empty() || latest_digest(conn)?.is_some_and(|d| d != wanted))
}

/// Name the groups that no grade manages on this connection.
fn mark_unmanaged<'a>(
    conn: &Connection,
    groups: impl Iterator<Item = &'a GroupDef>,
) -> Result<(), StorageError> {
    crate::unmanaged::set(conn, groups.map(|d| &d.id)).map_err(failed("unmanaged groups"))
}

/// Prepare a connection whose configuration defines no policy, because the
/// groups module is off. The stored policy stays; when its digest shows
/// that it left some group unmanaged, no grade manages any group here.
pub fn without_policy(conn: &Connection) -> Result<(), StorageError> {
    let stored = stored(conn)?;
    let exact = latest_digest(conn)?.is_none_or(|d| d == digest(&stored));
    mark_unmanaged(conn, stored.groups().filter(|_| !exact))
}

/// Read-only: whether the world matches `wanted`, for `check`.
pub fn verify(conn: &Connection, wanted: &Policy) -> Result<PolicyStatus, StorageError> {
    let pending = changes(conn, wanted)?;
    let digest = digest(wanted);
    Ok(PolicyStatus {
        revision: latest(conn)?,
        changed: differs(conn, &pending, &digest)?,
        digest,
    })
}

/// Bring the stored definitions to `wanted` as one new revision, or
/// confirm they already match. The caller holds the world lock.
pub fn seed(
    conn: &mut Connection,
    wanted: &Policy,
    now: i64,
) -> Result<PolicyStatus, StorageError> {
    let tx = Transaction::immediate(conn).map_err(failed("group policy begin"))?;
    let status = seed_in(&tx, wanted, now)?;
    tx.commit().map_err(failed("group policy commit"))?;
    Ok(status)
}

/// [`seed`] inside the caller's transaction, which commits or rolls back
/// the new revision with whatever else it holds (an offline grant).
pub fn seed_in(
    tx: &Transaction<'_>,
    wanted: &Policy,
    now: i64,
) -> Result<PolicyStatus, StorageError> {
    let pending = changes(tx, wanted)?;
    let current = latest(tx)?;
    let digest = digest(wanted);
    mark_unmanaged(
        tx,
        wanted.groups().filter(|d| d.manager_min_grade.is_none()),
    )?;
    if !differs(tx, &pending, &digest)? {
        return Ok(PolicyStatus {
            revision: current,
            digest,
            changed: false,
        });
    }
    let revision = current.unwrap_or(0) + 1;
    let write = failed("group policy");
    tx.execute(
        "INSERT INTO group_policy_revisions (revision, digest, applied_at) VALUES (?1, ?2, ?3)",
        params![revision, digest, now],
    )
    .map_err(&write)?;
    for change in &pending {
        apply_change(tx, change, revision).map_err(&write)?;
    }
    tx.execute(
        "INSERT INTO audit_events (sequence, action, subject, at) VALUES (NULL, 'groups.policy', ?1, ?2)",
        params![format!("revision {revision}"), now],
    )
    .map_err(&write)?;
    let event = tx.last_insert_rowid();
    retype_primaries(tx, event, &format!("policy revision {revision}"))?;
    Ok(PolicyStatus {
        revision: Some(revision),
        digest,
        changed: true,
    })
}

fn insert_grade(
    tx: &Transaction<'_>,
    group: &GroupId,
    grade: Grade,
    label: &Label,
    revision: i64,
) -> rusqlite::Result<usize> {
    tx.execute(
        "INSERT INTO group_grades (group_id, grade, label, revision) VALUES (?1, ?2, ?3, ?4)",
        params![group.as_str(), grade.get(), label.as_str(), revision],
    )
}

fn apply_change(
    tx: &Transaction<'_>,
    change: &PolicyChange,
    revision: i64,
) -> rusqlite::Result<()> {
    match change {
        PolicyChange::RemoveGroup(group) => {
            tx.execute(
                "DELETE FROM group_grades WHERE group_id = ?1",
                [group.as_str()],
            )?;
            tx.execute(
                "DELETE FROM group_definitions WHERE group_id = ?1",
                [group.as_str()],
            )?;
        }
        PolicyChange::RemoveGrade { group, grade } => {
            tx.execute(
                "DELETE FROM group_grades WHERE group_id = ?1 AND grade = ?2",
                params![group.as_str(), grade.get()],
            )?;
        }
        PolicyChange::UpdateGroup {
            group,
            label,
            manager_min_grade,
            kind,
            default_duty,
        } => {
            tx.execute(
                "UPDATE group_definitions SET label = ?2, manager_min_grade = ?3, revision = ?4, \
                 group_type = ?5, default_duty = ?6 WHERE group_id = ?1",
                params![
                    group.as_str(),
                    label.as_str(),
                    manager_min_grade.get(),
                    revision,
                    kind.as_str(),
                    default_duty
                ],
            )?;
        }
        PolicyChange::AddGroup(def) => {
            tx.execute(
                "INSERT INTO group_definitions \
                 (group_id, label, manager_min_grade, revision, group_type, default_duty) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    def.id.as_str(),
                    def.label.as_str(),
                    def.stored_manager().get(),
                    revision,
                    def.kind.as_str(),
                    def.default_duty
                ],
            )?;
            for (n, label) in def.grades().iter().enumerate() {
                if let Ok(grade) = Grade::new(n as u32) {
                    insert_grade(tx, &def.id, grade, label, revision)?;
                }
            }
        }
        PolicyChange::AddGrade {
            group,
            grade,
            label,
        } => {
            insert_grade(tx, group, *grade, label, revision)?;
        }
        PolicyChange::RelabelGrade {
            group,
            grade,
            label,
        } => {
            tx.execute(
                "UPDATE group_grades SET label = ?3, revision = ?4 WHERE group_id = ?1 AND grade = ?2",
                params![group.as_str(), grade.get(), label.as_str(), revision],
            )?;
        }
        PolicyChange::SetType { kind, rules } => {
            tx.execute(
                "INSERT INTO group_types (group_type, max_memberships, primary_allowed, revision) \
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT (group_type) DO UPDATE SET \
                 max_memberships = excluded.max_memberships, \
                 primary_allowed = excluded.primary_allowed, revision = excluded.revision",
                params![
                    kind.as_str(),
                    rules.max_memberships() as i64,
                    rules.primary,
                    revision
                ],
            )?;
        }
        PolicyChange::RemoveType(kind) => {
            tx.execute(
                "DELETE FROM group_types WHERE group_type = ?1",
                [kind.as_str()],
            )?;
        }
    }
    Ok(())
}

/// After a revision: every primary takes its group's type. A primary the
/// type does not allow, or that meets another primary of the new type, is
/// cleared and journalled against the revision's audit `event`.
fn retype_primaries(tx: &Transaction<'_>, event: i64, reason: &str) -> Result<(), StorageError> {
    let write = failed("group primaries");
    let fault = |f: fsx_core::outcome::Fault| StorageError::Failed(f.to_string());
    let mut stmt = tx
        .prepare(
            "SELECT p.character_id, p.group_id, d.group_type FROM character_primary_groups p \
             JOIN group_definitions d ON d.group_id = p.group_id \
             WHERE p.group_type <> d.group_type OR EXISTS (SELECT 1 FROM group_types t \
               WHERE t.group_type = d.group_type AND t.primary_allowed = 0) \
             ORDER BY p.character_id, p.group_id",
        )
        .map_err(&write)?;
    let moved = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(&write)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(&write)?;
    for (character, group, kind) in moved {
        let group_id = GroupId::parse(&group).map_err(|_| invalid("primary group"))?;
        let kind = GroupType::parse(&kind).map_err(|_| invalid("type"))?;
        let taken: bool = tx
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM character_primary_groups \
                 WHERE character_id = ?1 AND group_type = ?2)",
                params![character, kind.as_str()],
                |r| r.get(0),
            )
            .map_err(&write)?;
        if taken || !rules_of(tx, &kind).map_err(fault)?.primary {
            tx.execute(
                "DELETE FROM character_primary_groups WHERE character_id = ?1 AND group_id = ?2",
                params![character, group],
            )
            .map_err(&write)?;
            journal(
                tx,
                Link::Offline { event, reason },
                &character,
                &group_id,
                "primary_cleared",
                (None, None),
            )
            .map_err(fault)?;
        } else {
            tx.execute(
                "UPDATE character_primary_groups SET group_type = ?3 \
                 WHERE character_id = ?1 AND group_id = ?2",
                params![character, group, kind.as_str()],
            )
            .map_err(&write)?;
        }
    }
    Ok(())
}

/// The result of an offline grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Granted {
    pub previous: Option<Grade>,
    /// False when the character already held exactly this grade.
    pub changed: bool,
}

/// Check an operator's reason: trimmed, 1–200 characters, no controls.
pub fn check_reason(reason: &str) -> Result<(), StorageError> {
    let ok = !reason.is_empty()
        && reason.trim() == reason
        && reason.chars().count() <= MAX_REASON
        && !reason.chars().any(char::is_control);
    if ok {
        Ok(())
    } else {
        Err(StorageError::refused(
            "--reason must be trimmed, 1–200 characters, without control characters",
        ))
    }
}

/// The audited offline membership grant that provisions a first supervisor.
/// Sets the character's grade in `group`, joining it if needed; never changes
/// the primary group. The audit event names `operator`; an identical grant by
/// anyone changes nothing. The caller holds the world lock and has seeded the
/// configured policy.
pub fn grant(
    conn: &mut Connection,
    character: &CharacterId,
    group: &GroupId,
    grade: Grade,
    reason: &str,
    operator: &OperatorName,
    now: i64,
) -> Result<Granted, StorageError> {
    crate::offline::grant(conn, |tx| {
        let granted = grant_in(tx, character, group, grade, reason, operator, now)?;
        Ok((granted, granted.changed))
    })
}

/// [`grant`] inside the caller's transaction, after [`seed_in`] when the
/// configured policy is not seeded yet. A refusal writes nothing itself;
/// the caller's transaction rolls back whatever came before.
pub fn grant_in(
    tx: &Transaction<'_>,
    character: &CharacterId,
    group: &GroupId,
    grade: Grade,
    reason: &str,
    operator: &OperatorName,
    now: i64,
) -> Result<Granted, StorageError> {
    check_reason(reason)?;
    let fault = |f: fsx_core::outcome::Fault| StorageError::Failed(f.to_string());
    let who = character.as_str();
    if !active(tx, who).map_err(fault)? {
        return Err(StorageError::refused(crate::characters::unknown(who)));
    }
    let def = definition(tx, group).map_err(fault)?.ok_or_else(|| {
        StorageError::refused(format!("group {group} is not defined in this world"))
    })?;
    if !def.defines(grade) {
        return Err(StorageError::refused(format!(
            "group {group} has no grade {}",
            grade.get()
        )));
    }
    let previous = grade_of(tx, who, group).map_err(fault)?;
    let change = match previous {
        Some(g) if g == grade => Change::Keep(g),
        Some(from) => Change::Regrade { from, to: grade },
        None if memberships(tx, who).map_err(fault)? >= MAX_MEMBERSHIPS => {
            return Err(StorageError::refused(format!(
                "character {who} already has {MAX_MEMBERSHIPS} memberships"
            )));
        }
        None if type_memberships(tx, who, &def.kind).map_err(fault)?
            >= rules_of(tx, &def.kind).map_err(fault)?.max_memberships() =>
        {
            return Err(StorageError::refused(format!(
                "character {who} already holds the most groups of type {}",
                def.kind
            )));
        }
        None => Change::Join(grade),
    };
    if change == Change::Keep(grade) {
        return Ok(Granted {
            previous,
            changed: false,
        });
    }
    tx.execute(
        "INSERT INTO audit_events (sequence, action, subject, at, operator) \
         VALUES (NULL, 'groups.grant', ?1, ?2, ?3)",
        params![who, now, operator.as_str()],
    )
    .map_err(failed("grant audit"))?;
    let event = tx.last_insert_rowid();
    apply(tx, Link::Offline { event, reason }, who, group, change).map_err(fault)?;
    Ok(Granted {
        previous,
        changed: true,
    })
}
