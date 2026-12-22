// SPDX-License-Identifier: GPL-3.0-only
//! Groups and permissions.
//!
//! A group has numeric grades 0–255. Membership and the primary group are
//! durable; duty is a session flag the core keeps for the current primary.
//! A manager is a current member at or above the group's manager threshold.
//! Nobody manages themselves, a peer or a superior, or grants a grade at or
//! above their own. The same rules apply to offline targets.
//!
//! The deciders here take facts read inside the storage transaction and
//! return the change to apply or the first applicable business refusal:
//! `POLICY_DENIED` for a denied actor, `STATE_CHANGED` for a stale grade
//! expectation, `LIMIT_EXCEEDED` past 16 memberships or past the
//! memberships its type allows.
//!
//! Each group has a type, `job` unless configured. A type caps the
//! memberships a character holds in its groups and may allow one primary
//! group; the primary of type `job` is the projected job. Staff changes
//! ([`ManageAny`]) need no manager actor: a resource-level grant and a reason
//! instead, with the same expectations and caps.

use crate::group_policy::GroupDef;
use fsx_types::{CharacterId, ReceiptReason};
use std::fmt;

/// Most memberships per character.
pub const MAX_MEMBERSHIPS: usize = 16;
/// Catalog keys are 1–48 characters.
pub const MAX_GROUP_ID: usize = 48;
pub const MAX_LABEL_CHARS: usize = 48;
pub const MAX_LABEL_BYTES: usize = 192;
/// Command schema version for `groups.*` receipts.
pub const GROUPS_VERSION: &str = "1.0";
/// Group type keys are 1–32 characters.
pub const MAX_TYPE: usize = 32;
/// Configured group types at most.
pub const MAX_TYPES: usize = 16;
/// The type of a group without one, whose primary is the projected job.
pub const JOB: &str = "job";
/// Characters in a staff reason.
pub const MAX_REASON: usize = 48;
/// Members per `groups.members` page.
pub const MEMBERS_PAGE: usize = 32;
/// Characters in a `groups.members` name search.
pub const MAX_NAME_QUERY: usize = 48;

/// Why a group value was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupError {
    GroupId,
    Grade,
    Label,
    NoGrades,
    GradeGap,
    ManagerGrade,
    Duplicate,
    Type,
    MaxMemberships,
    Reason,
}

impl fmt::Display for GroupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            GroupError::GroupId => {
                "group ID must be 1–48 lowercase letters, digits, dots, underscores or hyphens, starting with a letter"
            }
            GroupError::Grade => "grade must be from 0 to 255",
            GroupError::Label => {
                "label must be trimmed, 1–48 characters, at most 192 bytes, without control characters"
            }
            GroupError::NoGrades => "a group needs at least grade 0",
            GroupError::GradeGap => "grades must be contiguous from 0, each given once",
            GroupError::ManagerGrade => "manager_min_grade must be one of the group's grades",
            GroupError::Duplicate => "group is defined twice",
            GroupError::Type => {
                "a group type is 1–32 lowercase letters, digits or underscores, starting with a letter"
            }
            GroupError::MaxMemberships => "max_memberships must be from 1 to 16",
            GroupError::Reason => "a reason is 1–48 characters of a-z 0-9 . _ -",
        })
    }
}

impl std::error::Error for GroupError {}

/// A group's catalog key: 1–48 lowercase ASCII letters, digits, dots,
/// underscores or hyphens, starting with a letter. No implied hierarchy.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GroupId(String);

impl GroupId {
    pub fn parse(text: &str) -> Result<GroupId, GroupError> {
        let ok = !text.is_empty()
            && text.len() <= MAX_GROUP_ID
            && text.as_bytes()[0].is_ascii_lowercase()
            && text.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
            });
        if ok {
            Ok(GroupId(text.to_owned()))
        } else {
            Err(GroupError::GroupId)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for GroupId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for GroupId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GroupId({})", self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Grade(u8);

impl Grade {
    pub fn new(n: u32) -> Result<Grade, GroupError> {
        u8::try_from(n).map(Grade).map_err(|_| GroupError::Grade)
    }

    pub const fn get(self) -> u8 {
        self.0
    }
}

/// A group type key: 1–32 lowercase ASCII letters, digits or underscores,
/// starting with a letter. A free key: `job` is the type whose primary is the
/// projected job.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GroupType(String);

impl GroupType {
    pub fn parse(text: &str) -> Result<GroupType, GroupError> {
        let b = text.as_bytes();
        let ok = (1..=MAX_TYPE).contains(&b.len())
            && b[0].is_ascii_lowercase()
            && b.iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_');
        if ok {
            Ok(GroupType(text.to_owned()))
        } else {
            Err(GroupError::Type)
        }
    }

    /// The default type.
    pub fn job() -> GroupType {
        GroupType(JOB.to_owned())
    }

    pub fn is_job(&self) -> bool {
        self.0 == JOB
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for GroupType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `[groups.types.<type>]`: how many of its groups a character may hold,
/// and whether one of them may be its primary. A type without a table
/// (only `job` may lack one) has the defaults: 16 and a primary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypeRules {
    max_memberships: u8,
    pub primary: bool,
}

impl TypeRules {
    pub fn new(max_memberships: u32, primary: bool) -> Result<TypeRules, GroupError> {
        u8::try_from(max_memberships)
            .ok()
            .filter(|n| (1..=MAX_MEMBERSHIPS).contains(&usize::from(*n)))
            .map(|max_memberships| TypeRules {
                max_memberships,
                primary,
            })
            .ok_or(GroupError::MaxMemberships)
    }

    pub fn max_memberships(self) -> usize {
        usize::from(self.max_memberships)
    }
}

impl Default for TypeRules {
    fn default() -> TypeRules {
        TypeRules {
            max_memberships: MAX_MEMBERSHIPS as u8,
            primary: true,
        }
    }
}

/// A staff change's reason: 1–48 characters of `a-z 0-9. _ -`, kept in the
/// receipt and the membership journal.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StaffReason(String);

impl StaffReason {
    pub fn parse(text: &str) -> Result<StaffReason, GroupError> {
        let b = text.as_bytes();
        let ok = (1..=MAX_REASON).contains(&b.len())
            && b.iter().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
            });
        if ok {
            Ok(StaffReason(text.to_owned()))
        } else {
            Err(GroupError::Reason)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A group or grade label: trimmed, 1–48 Unicode scalar values, at most 192
/// bytes, no control characters. Rendered as plain text.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Label(String);

impl Label {
    pub fn parse(text: &str) -> Result<Label, GroupError> {
        let ok = !text.is_empty()
            && text.trim() == text
            && text.len() <= MAX_LABEL_BYTES
            && text.chars().count() <= MAX_LABEL_CHARS
            && !text.chars().any(char::is_control);
        if ok {
            Ok(Label(text.to_owned()))
        } else {
            Err(GroupError::Label)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A JSON string literal for `text`. Group values carry no control
/// characters, so only quotes and backslashes need escaping.
pub(crate) fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The grade a manager expects the target to hold right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expected {
    Absent,
    Grade(Grade),
}

impl Expected {
    fn intent(self) -> String {
        match self {
            Expected::Absent => "\"absent\"".into(),
            Expected::Grade(g) => g.get().to_string(),
        }
    }

    fn matches(self, current: Option<Grade>) -> bool {
        match self {
            Expected::Absent => current.is_none(),
            Expected::Grade(g) => current == Some(g),
        }
    }
}

/// Stored facts for a management decision, read inside the transaction.
#[derive(Clone, Copy, Debug)]
pub struct Facts<'a> {
    /// The group's definition; None if the group is not defined.
    pub definition: Option<&'a GroupDef>,
    /// The actor's current grade in the group.
    pub actor_grade: Option<Grade>,
    /// The target is the actor.
    pub is_self: bool,
    /// The target is an existing, active character.
    pub target_active: bool,
    /// The target's current grade in the group.
    pub target_grade: Option<Grade>,
    /// How many groups the target belongs to.
    pub target_memberships: usize,
    /// How many groups of this group's type the target belongs to.
    pub target_type_memberships: usize,
    /// The rules of this group's type.
    pub rules: TypeRules,
}

/// The change that puts the target at `grade`: a join within both caps, a
/// regrade or nothing.
fn membership_change(f: &Facts<'_>, grade: Grade) -> Result<Change, ReceiptReason> {
    Ok(match f.target_grade {
        None if f.target_memberships >= MAX_MEMBERSHIPS
            || f.target_type_memberships >= f.rules.max_memberships() =>
        {
            return Err(ReceiptReason::LimitExceeded);
        }
        None => Change::Join(grade),
        Some(g) if g == grade => Change::Keep(g),
        Some(from) => Change::Regrade { from, to: grade },
    })
}

/// The membership change a decision allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// A new membership at this grade.
    Join(Grade),
    /// An existing membership moves between grades.
    Regrade { from: Grade, to: Grade },
    /// Already at the requested grade: nothing to write.
    Keep(Grade),
    /// The membership at this grade ends.
    Leave(Grade),
}

/// The actor's authority over the target in this group, or `POLICY_DENIED`.
/// Uses the target's actual grade, so a stale expectation never lets a
/// manager touch a peer or superior.
fn authority<'a>(f: &Facts<'a>) -> Result<(&'a GroupDef, Grade), ReceiptReason> {
    let denied = ReceiptReason::PolicyDenied;
    let def = f.definition.ok_or(denied)?;
    let actor = f.actor_grade.filter(|g| def.may_manage(*g)).ok_or(denied)?;
    if f.is_self || !f.target_active || f.target_grade.is_some_and(|t| t >= actor) {
        return Err(denied);
    }
    Ok((def, actor))
}

/// Validated `groups.assign` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssignGroup {
    pub target: CharacterId,
    pub group: GroupId,
    pub grade: Grade,
    pub expected: Expected,
}

impl AssignGroup {
    /// `["groups.assign","1.0",targetId,groupId,grade,expectedGrade]`.
    pub fn intent(&self) -> String {
        format!(
            "[\"groups.assign\",\"{GROUPS_VERSION}\",{},{},{},{}]",
            quote(self.target.as_str()),
            quote(self.group.as_str()),
            self.grade.get(),
            self.expected.intent()
        )
    }

    /// Insert or update a valid grade below the manager's own. Never
    /// changes the primary group.
    pub fn decide(&self, f: &Facts<'_>) -> Result<Change, ReceiptReason> {
        let (def, actor) = authority(f)?;
        if self.grade >= actor || !def.defines(self.grade) {
            return Err(ReceiptReason::PolicyDenied);
        }
        if !self.expected.matches(f.target_grade) {
            return Err(ReceiptReason::StateChanged);
        }
        membership_change(f, self.grade)
    }
}

/// Validated `groups.remove` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoveGroup {
    pub target: CharacterId,
    pub group: GroupId,
    pub expected: Grade,
}

impl RemoveGroup {
    /// `["groups.remove","1.0",targetId,groupId,expectedGrade]`.
    pub fn intent(&self) -> String {
        format!(
            "[\"groups.remove\",\"{GROUPS_VERSION}\",{},{},{}]",
            quote(self.target.as_str()),
            quote(self.group.as_str()),
            self.expected.get()
        )
    }

    /// Remove the matching membership. The caller clears the primary group
    /// if it was this one.
    pub fn decide(&self, f: &Facts<'_>) -> Result<Change, ReceiptReason> {
        authority(f)?;
        if f.target_grade != Some(self.expected) {
            return Err(ReceiptReason::StateChanged);
        }
        Ok(Change::Leave(self.expected))
    }
}

/// Validated `groups.setPrimary` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetPrimary {
    pub group: GroupId,
}

/// What `groups.setPrimary` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrimaryChange {
    /// The group becomes primary at this grade.
    Set(Grade),
    /// It already is: nothing to write.
    Keep(Grade),
}

impl SetPrimary {
    /// `["groups.setPrimary","1.0",groupId]`.
    pub fn intent(&self) -> String {
        format!(
            "[\"groups.setPrimary\",\"{GROUPS_VERSION}\",{}]",
            quote(self.group.as_str())
        )
    }

    /// Select one of the actor's current memberships: `grade` is the actor's
    /// grade in the group, `current` the actor's primary of the group's
    /// type, `allowed` whether that type allows a primary.
    pub fn decide(
        &self,
        grade: Option<Grade>,
        current: Option<&GroupId>,
        allowed: bool,
    ) -> Result<PrimaryChange, ReceiptReason> {
        let grade = grade
            .filter(|_| allowed)
            .ok_or(ReceiptReason::PolicyDenied)?;
        if current == Some(&self.group) {
            Ok(PrimaryChange::Keep(grade))
        } else {
            Ok(PrimaryChange::Set(grade))
        }
    }
}

/// A staff change: `groups.assignAny`, `groups.removeAny` or
/// `groups.setPrimaryAny`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StaffChange {
    Assign(AssignGroup),
    Remove(RemoveGroup),
    SetPrimary { target: CharacterId, group: GroupId },
}

/// Validated staff input: a change on any character, by a resource with
/// `groups.manage_any`, without a manager actor, and its reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManageAny {
    pub change: StaffChange,
    pub reason: StaffReason,
}

impl ManageAny {
    /// The wire method and receipt command.
    pub fn command(&self) -> &'static str {
        match self.change {
            StaffChange::Assign(_) => "groups.assignAny",
            StaffChange::Remove(_) => "groups.removeAny",
            StaffChange::SetPrimary { .. } => "groups.setPrimaryAny",
        }
    }

    pub fn target(&self) -> &CharacterId {
        match &self.change {
            StaffChange::Assign(i) => &i.target,
            StaffChange::Remove(i) => &i.target,
            StaffChange::SetPrimary { target, .. } => target,
        }
    }

    pub fn group(&self) -> &GroupId {
        match &self.change {
            StaffChange::Assign(i) => &i.group,
            StaffChange::Remove(i) => &i.group,
            StaffChange::SetPrimary { group, .. } => group,
        }
    }

    /// `["groups.assignAny","1.0",targetId,groupId,grade,expectedGrade,reason]`,
    /// `["groups.removeAny","1.0",targetId,groupId,expectedGrade,reason]` or
    /// `["groups.setPrimaryAny","1.0",targetId,groupId,reason]`.
    pub fn intent(&self) -> String {
        let head = format!(
            "[\"{}\",\"{GROUPS_VERSION}\",{},{}",
            self.command(),
            quote(self.target().as_str()),
            quote(self.group().as_str())
        );
        let middle = match &self.change {
            StaffChange::Assign(i) => format!(",{},{}", i.grade.get(), i.expected.intent()),
            StaffChange::Remove(i) => format!(",{}", i.expected.get()),
            StaffChange::SetPrimary { .. } => String::new(),
        };
        format!("{head}{middle},{}]", quote(self.reason.as_str()))
    }

    /// A staff assignment or removal: a defined group and grade, an
    /// active target, the expected grade, and the same caps as a
    /// manager's. No actor rules apply. `None` for a primary change,
    /// which [`SetPrimary::decide`] decides for the target.
    pub fn decide(&self, f: &Facts<'_>) -> Option<Result<Change, ReceiptReason>> {
        let defined = |g: Grade| f.definition.is_some_and(|d| d.defines(g));
        Some(match &self.change {
            StaffChange::Assign(i) => {
                if !f.target_active || !defined(i.grade) {
                    Err(ReceiptReason::PolicyDenied)
                } else if !i.expected.matches(f.target_grade) {
                    Err(ReceiptReason::StateChanged)
                } else {
                    membership_change(f, i.grade)
                }
            }
            StaffChange::Remove(i) => {
                if !f.target_active || f.definition.is_none() {
                    Err(ReceiptReason::PolicyDenied)
                } else if f.target_grade != Some(i.expected) {
                    Err(ReceiptReason::StateChanged)
                } else {
                    Ok(Change::Leave(i.expected))
                }
            }
            StaffChange::SetPrimary { .. } => return None,
        })
    }
}
