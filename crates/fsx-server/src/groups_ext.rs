// SPDX-License-Identifier: GPL-3.0-only
//! Group members, staff management and the group catalog:
//! wire parsing and the catalog pages the link answers from the
//! configuration.
//!
//! `groups.members` is an actor read for a manager of the group;
//! `groups.membersAny` is its resource-level form under `groups.read_any`.
//! `groups.assignAny`, `groups.removeAny` and `groups.setPrimaryAny` are
//! resource-level staff changes under `groups.manage_any`, each with a
//! reason. `groups.catalog` pages every configured group with its type,
//! grades and pay, fixed for the process, like `inventory.catalog`.

use crate::calls::invalid;
use crate::config::Config;
use crate::identity_ext::exact_or_subset;
use fsx_core::executor::{At, Command};
use fsx_core::outcome::Refusal;
use fsx_domain::groups::{
    AssignGroup, Expected, Grade, GroupId, MAX_NAME_QUERY, ManageAny, RemoveGroup, StaffChange,
    StaffReason,
};
use fsx_protocol::{Object, Value};
use fsx_types::{CharacterId, ErrorCode, OperationId, ResourceName};
use serde_json::json;

/// Grades per `groups.catalog` page.
pub const CATALOG_PAGE: usize = 32;

fn character(input: &Object) -> Result<CharacterId, Refusal> {
    match input.get("targetId") {
        Some(Value::Str(s)) => CharacterId::parse(s).map_err(|_| invalid("targetId is not valid")),
        _ => Err(invalid("targetId must be a string")),
    }
}

fn group(input: &Object) -> Result<GroupId, Refusal> {
    match input.get("groupId") {
        Some(Value::Str(s)) => GroupId::parse(s).map_err(|_| invalid("groupId is not valid")),
        _ => Err(invalid("groupId must be a string")),
    }
}

fn grade(input: &Object, key: &str) -> Result<Grade, Refusal> {
    match input.get(key) {
        Some(Value::Int(n)) => Grade::new(*n).map_err(|_| invalid("grades are from 0 to 255")),
        _ => Err(invalid("grades are integers from 0 to 255")),
    }
}

fn reason(input: &Object) -> Result<StaffReason, Refusal> {
    match input.get("reason") {
        Some(Value::Str(s)) => StaffReason::parse(s)
            .map_err(|_| invalid("reason is 1 to 48 characters of a-z 0-9 . _ -")),
        _ => Err(invalid("reason must be a string")),
    }
}

/// A name search: trimmed, 1–48 characters, no control characters,
/// matched case-insensitively (ASCII) inside display names.
fn name(input: &Object) -> Result<Option<String>, Refusal> {
    match input.get("name") {
        None => Ok(None),
        Some(Value::Str(s))
            if !s.is_empty()
                && s.trim() == s
                && s.chars().count() <= MAX_NAME_QUERY
                && !s.chars().any(char::is_control) =>
        {
            Ok(Some(s.to_ascii_lowercase()))
        }
        _ => Err(invalid("name is 1 to 48 characters")),
    }
}

/// The executor command of a group method; `at` is the session of
/// `groups.members` and `None` for the resource-level methods.
pub fn command(
    method: &str,
    at: Option<At>,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    let operation = move || operation.ok_or_else(|| invalid("operationId is required"));
    let staff = |change, input: &Object| -> Result<Command, Refusal> {
        Ok(Command::ManageGroupAny {
            resource: resource.clone(),
            operation: operation()?,
            input: ManageAny {
                change,
                reason: reason(input)?,
            },
        })
    };
    let members = matches!(
        (method, &at),
        ("groups.members", Some(_)) | ("groups.membersAny", None)
    );
    if members {
        exact_or_subset(input, &["groupId"], &["cursor", "name"])?;
        let cursor = match input.get("cursor") {
            None => None,
            Some(Value::Str(s)) if !s.is_empty() && s.len() <= 96 => Some(s.clone()),
            _ => return Err(invalid("cursor must be a short string")),
        };
        return Ok(Command::GroupMembers {
            at,
            group: group(input)?,
            name: name(input)?,
            cursor,
        });
    }
    match (method, at) {
        ("groups.assignAny", None) => {
            exact_or_subset(
                input,
                &["targetId", "groupId", "grade", "expectedGrade", "reason"],
                &[],
            )?;
            let expected = match input.get("expectedGrade") {
                Some(Value::Str(s)) if s == "absent" => Expected::Absent,
                Some(Value::Int(_)) => Expected::Grade(grade(input, "expectedGrade")?),
                _ => return Err(invalid("expectedGrade must be a grade or \"absent\"")),
            };
            let change = StaffChange::Assign(AssignGroup {
                target: character(input)?,
                group: group(input)?,
                grade: grade(input, "grade")?,
                expected,
            });
            staff(change, input)
        }
        ("groups.removeAny", None) => {
            exact_or_subset(
                input,
                &["targetId", "groupId", "expectedGrade", "reason"],
                &[],
            )?;
            let change = StaffChange::Remove(RemoveGroup {
                target: character(input)?,
                group: group(input)?,
                expected: grade(input, "expectedGrade")?,
            });
            staff(change, input)
        }
        ("groups.setPrimaryAny", None) => {
            exact_or_subset(input, &["targetId", "groupId", "reason"], &[])?;
            let change = StaffChange::SetPrimary {
                target: character(input)?,
                group: group(input)?,
            };
            staff(change, input)
        }
        ("groups.members", None) => Err(invalid("this method needs sessionId and generation")),
        (_, Some(_)) => Err(invalid("this method takes no sessionId or generation")),
        _ => Err(Refusal::new(ErrorCode::Unsupported, "unknown method")),
    }
}

/// One grade of the catalog's flat order: its group and grade number.
fn grade_rows(cfg: &Config) -> Vec<(&String, usize)> {
    cfg.groups
        .iter()
        .flat_map(|(id, g)| (0..g.grades.len()).map(move |n| (id, n)))
        .collect()
}

/// The configured types, `job` always among them with its rules.
fn types_value(cfg: &Config) -> serde_json::Value {
    let mut types: Vec<serde_json::Value> = cfg
        .group_types
        .iter()
        .map(|(k, t)| json!({"type": k, "maxMemberships": t.max_memberships, "primary": t.primary}))
        .collect();
    if !cfg.group_types.contains_key(fsx_domain::groups::JOB) {
        let rules = fsx_domain::groups::TypeRules::default();
        types.push(json!({"type": fsx_domain::groups::JOB,
            "maxMemberships": rules.max_memberships(), "primary": rules.primary}));
        types.sort_by(|a, b| a["type"].as_str().cmp(&b["type"].as_str()));
    }
    serde_json::Value::Array(types)
}

/// `groups.catalog`: a page of up to [`CATALOG_PAGE`] grades in group and
/// grade order. Each group on the page comes with its definition and the
/// page's grades of it; a group whose grades continue on the next page is
/// listed again there with the rest. Every page carries the types and the
/// `configDigest`; the cursor is bound to the digest.
pub(crate) fn catalog(cfg: &Config, input: &Object) -> Result<serde_json::Value, Refusal> {
    exact_or_subset(input, &[], &["cursor"])?;
    if !cfg.modules.iter().any(|m| m == "groups") {
        return Err(Refusal::new(
            ErrorCode::Unsupported,
            "groups are not enabled",
        ));
    }
    let digest = cfg.digest();
    let binding = &digest[..16];
    let stale = || {
        Refusal::new(
            ErrorCode::StaleCursor,
            "the cursor is not current; start a fresh listing",
        )
    };
    let start = match input.get("cursor") {
        None => 0,
        Some(Value::Str(c)) => c
            .strip_prefix("g1-")
            .and_then(|rest| rest.split_once('-'))
            .filter(|(_, bound)| *bound == binding)
            .and_then(|(n, _)| fsx_types::num::parse_decimal("cursor", n, 1 << 20).ok())
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(stale)?,
        Some(_) => return Err(invalid("cursor must be a string")),
    };
    let rows = grade_rows(cfg);
    if start > rows.len() {
        return Err(stale());
    }
    let end = start.saturating_add(CATALOG_PAGE).min(rows.len());
    let mut groups: Vec<serde_json::Value> = Vec::new();
    for (id, n) in &rows[start..end] {
        let same = groups
            .last()
            .is_some_and(|g| g["groupId"].as_str() == Some(id.as_str()));
        if !same {
            groups.push(group_value(cfg, id));
        }
        if let Some(last) = groups.last_mut()
            && let Some(list) = last["grades"].as_array_mut()
        {
            list.push(grade_value(cfg, id, *n));
        }
    }
    let mut v = json!({"configDigest": digest, "types": types_value(cfg), "groups": groups});
    if end < rows.len() {
        v["nextCursor"] = format!("g1-{end}-{binding}").into();
    }
    Ok(v)
}

/// A group's definition without its grades.
fn group_value(cfg: &Config, id: &str) -> serde_json::Value {
    let g = &cfg.groups[id];
    let account = GroupId::parse(id)
        .ok()
        .and_then(|gid| cfg.money.money.account(&gid))
        .map(|a| a.min_grade.get());
    group_entry(
        id,
        &g.label,
        &g.kind,
        g.manager_min_grade,
        g.default_duty,
        account,
    )
}

/// One catalog group: `managerMinGrade` is null when no grade manages it,
/// `accountMinGrade` only with an account.
pub(crate) fn group_entry(
    id: &str,
    label: &str,
    kind: &str,
    manager_min_grade: Option<u8>,
    default_duty: bool,
    account_min_grade: Option<u8>,
) -> serde_json::Value {
    let mut v = json!({
        "groupId": id,
        "label": label,
        "type": kind,
        "managerMinGrade": manager_min_grade,
        "defaultDuty": default_duty,
        "account": account_min_grade.is_some(),
        "grades": [],
    });
    if let Some(min) = account_min_grade {
        v["accountMinGrade"] = min.into();
    }
    v
}

/// One grade of a group: label, salary and `offDutyPay` (null without one).
fn grade_value(cfg: &Config, id: &str, n: usize) -> serde_json::Value {
    let g = &cfg.groups[id];
    let money = cfg.money.groups.get(id);
    let salary = money
        .and_then(|m| m.salaries.get(n))
        .map_or("0", String::as_str);
    let off_duty = money
        .and_then(|m| m.off_duty_pay.get(n))
        .and_then(Option::as_deref);
    grade_entry(n, &g.grades[n], salary, off_duty)
}

/// One catalog grade.
pub(crate) fn grade_entry(
    n: usize,
    label: &str,
    salary: &str,
    off_duty_pay: Option<&str>,
) -> serde_json::Value {
    json!({"grade": n, "label": label, "salary": salary, "offDutyPay": off_duty_pay})
}
