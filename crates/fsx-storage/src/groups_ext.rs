// SPDX-License-Identifier: GPL-3.0-only
//! Staff group changes and member pages.
//!
//! A staff change (`groups.assignAny`, `groups.removeAny`,
//! `groups.setPrimaryAny`) acts for a resource, not a manager actor: its
//! receipt belongs to the resource's reserved actor, and each journal entry
//! carries the change's reason. Every other rule of a manager's change
//! holds: defined groups and grades, an active target, the expected grade,
//! the membership caps and the type's primary rule. It follows the ordered
//! operation algorithm like every durable command.

use crate::groups::{
    Link, active, apply, bad, change_result, definition, disabled, entry, facts, grade_from,
    grade_of, primary_of, replay, rules_of, set_primary_row,
};
use crate::identity::{SqliteStorage, commit, integrity, outside_era, receipt, record};
use fsx_core::outcome::{Answer, Fault, Refusal};
use fsx_core::storage::{Actor, MemberQuery, MemberRows, MemberView, Scope};
use fsx_domain::groups::{ManageAny, PrimaryChange, SetPrimary, StaffChange};
use fsx_domain::identity::DisplayName;
use fsx_types::{CharacterId, EraId, ErrorCode};
use rusqlite::params;

/// A staff change, one transaction.
pub(crate) fn manage_any(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &ManageAny,
    now: i64,
) -> Result<Answer, Fault> {
    if !s.modules.groups {
        return Ok(Err(disabled()));
    }
    let command = input.command();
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
    if !matches!(scope.actor, Actor::Resource(_)) {
        return Err(Fault::Integrity(
            "a staff group change without its resource scope".into(),
        ));
    }
    let target = input.target().as_str();
    let group = input.group();
    let reason = input.reason.as_str();
    let def = definition(&tx, group)?;
    let row = match &input.change {
        StaffChange::Assign(_) | StaffChange::Remove(_) => {
            let f = facts(&tx, def.as_ref(), None, target, group)?;
            let decision = input
                .decide(&f)
                .ok_or_else(|| Fault::Integrity("a membership change without a decision".into()))?;
            match decision {
                Err(why) => record(
                    &tx,
                    scope,
                    era,
                    &entry(command, &intent, Err(why), target),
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
                    let link = Link::Staff {
                        sequence: row.sequence,
                        reason,
                    };
                    apply(&tx, link, target, group, change)?;
                    row
                }
            }
        }
        StaffChange::SetPrimary { .. } => {
            let grade = if active(&tx, target)? {
                grade_of(&tx, target, group)?
            } else {
                None
            };
            let kind = def.map(|d| d.kind);
            let (current, allowed) = match &kind {
                Some(k) => (primary_of(&tx, target, k)?, rules_of(&tx, k)?.primary),
                None => (None, false),
            };
            let primary = SetPrimary {
                group: group.clone(),
            };
            // An undefined group has no type and allows no primary.
            match primary.decide(grade, current.as_ref(), allowed) {
                Err(why) => record(
                    &tx,
                    scope,
                    era,
                    &entry(command, &intent, Err(why), target),
                    now,
                )?,
                Ok(change) => {
                    let kind = kind
                        .as_ref()
                        .ok_or_else(|| Fault::Integrity("a primary without a type".into()))?;
                    let g = match change {
                        PrimaryChange::Set(g) | PrimaryChange::Keep(g) => g,
                    };
                    let result = serde_json::json!({
                        "characterId": target, "groupId": group.as_str(), "grade": g.get(),
                    })
                    .to_string();
                    let row = record(
                        &tx,
                        scope,
                        era,
                        &entry(command, &intent, Ok(&result), target),
                        now,
                    )?;
                    if let PrimaryChange::Set(_) = change {
                        let link = Link::Staff {
                            sequence: row.sequence,
                            reason,
                        };
                        set_primary_row(&tx, link, target, kind, group, current.as_ref())?;
                    }
                    row
                }
            }
        }
    };
    commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}

/// A page of a group's active members in character order, with the
/// group's manager grade, if it has one. `INVALID_ARGUMENT` for a group not defined.
pub(crate) fn members(
    s: &mut SqliteStorage,
    query: MemberQuery<'_>,
) -> Result<Result<MemberRows, Refusal>, Fault> {
    if !s.modules.groups {
        return Ok(Err(disabled()));
    }
    let Some(def) = definition(&s.conn, query.group)? else {
        return Ok(Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "groupId is not a defined group",
        )));
    };
    let limit = i64::try_from(query.limit).map_err(|_| bad("page size"))?;
    let mut stmt = s
        .conn
        .prepare_cached(
            "SELECT m.character_id, c.display_name, m.grade FROM character_groups m \
             JOIN characters c ON c.character_id = m.character_id \
             WHERE m.group_id = ?1 AND c.status = 'active' AND m.character_id > ?2 \
             AND (?3 IS NULL OR instr(lower(c.display_name), ?3) > 0) \
             ORDER BY m.character_id LIMIT ?4",
        )
        .map_err(integrity)?;
    let rows = stmt
        .query_map(
            params![
                query.group.as_str(),
                query.after.map_or("", CharacterId::as_str),
                query.name,
                limit
            ],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )
        .map_err(integrity)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(integrity)?;
    let items = rows
        .into_iter()
        .map(|(id, name, grade)| {
            Ok(MemberView {
                character: CharacterId::parse(&id).map_err(|_| bad("character ID"))?,
                display_name: DisplayName::parse(&name).map_err(|_| bad("display name"))?,
                grade: grade_from(grade).ok_or_else(|| bad("grade"))?,
            })
        })
        .collect::<Result<Vec<_>, Fault>>()?;
    Ok(Ok((def.manager_min_grade, items)))
}
