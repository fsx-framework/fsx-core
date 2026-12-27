// SPDX-License-Identifier: GPL-3.0-only
//! Group definitions and their versioned policy.
//!
//! A definition has a label, contiguous grades from 0 and, unless no grade
//! manages the group, a manager threshold that names one of them. The operator's configuration is the
//! wanted policy; the world stores the applied one. [`plan`] turns the
//! difference into ordered changes, and refuses any change that would drop
//! a grade or a group that still has members: those need a migration that
//! reassigns every affected member first.
//!
//! A definition also has a type and whether its members start on duty; the
//! policy holds the rules of each configured type.

use crate::groups::{Grade, GroupError, GroupId, GroupType, Label, TypeRules, quote};
use std::collections::BTreeMap;
use std::fmt;

/// Most grades in one group: 0 to 255.
pub const MAX_GRADES: usize = 256;

/// One validated group definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupDef {
    pub id: GroupId,
    pub label: Label,
    /// `None`: no grade manages the group.
    pub manager_min_grade: Option<Grade>,
    grades: Vec<Label>,
    /// The highest grade.
    top: Grade,
    /// `job` unless configured.
    pub kind: GroupType,
    /// Members start on duty when this is their job.
    pub default_duty: bool,
}

impl GroupDef {
    /// Validate a definition. `grades` may come in any order but must hold
    /// every number from 0 to its highest grade exactly once, and the
    /// manager threshold, when there is one, must be one of them.
    pub fn new(
        id: GroupId,
        label: Label,
        manager_min_grade: impl Into<Option<Grade>>,
        grades: Vec<(u32, Label)>,
    ) -> Result<GroupDef, GroupError> {
        let manager_min_grade = manager_min_grade.into();
        if grades.is_empty() {
            return Err(GroupError::NoGrades);
        }
        if grades.len() > MAX_GRADES {
            return Err(GroupError::Grade);
        }
        let mut slots: Vec<Option<Label>> = vec![None; grades.len()];
        for (n, label) in grades {
            let slot = usize::try_from(n)
                .ok()
                .and_then(|i| slots.get_mut(i))
                .ok_or(GroupError::GradeGap)?;
            if slot.replace(label).is_some() {
                return Err(GroupError::GradeGap);
            }
        }
        let grades: Vec<Label> = slots
            .into_iter()
            .collect::<Option<_>>()
            .ok_or(GroupError::GradeGap)?;
        let top = u32::try_from(grades.len() - 1)
            .map_err(|_| GroupError::Grade)
            .and_then(Grade::new)?;
        if manager_min_grade.is_some_and(|m| m > top) {
            return Err(GroupError::ManagerGrade);
        }
        Ok(GroupDef {
            id,
            label,
            manager_min_grade,
            grades,
            top,
            kind: GroupType::job(),
            default_duty: false,
        })
    }

    /// The same definition with a type and its default duty.
    pub fn typed(mut self, kind: GroupType, default_duty: bool) -> GroupDef {
        self.kind = kind;
        self.default_duty = default_duty;
        self
    }

    /// Whether type and duty are the defaults, which the canonical text
    /// leaves out so a policy from before types keeps its digest.
    fn plain(&self) -> bool {
        self.kind.is_job() && !self.default_duty
    }

    /// Grade labels, indexed by grade.
    pub fn grades(&self) -> &[Label] {
        &self.grades
    }

    pub fn defines(&self, grade: Grade) -> bool {
        usize::from(grade.get()) < self.grades.len()
    }

    pub fn grade_label(&self, grade: Grade) -> Option<&Label> {
        self.grades.get(usize::from(grade.get()))
    }

    /// Whether a member at `grade` may manage this group.
    pub fn may_manage(&self, grade: Grade) -> bool {
        self.manager_min_grade.is_some_and(|m| grade >= m)
    }

    /// The manager grade a world stores: the highest grade for a group
    /// that no grade manages, which the stored policy digest tells apart.
    pub fn stored_manager(&self) -> Grade {
        self.manager_min_grade.unwrap_or(self.top)
    }
}

/// A complete set of definitions, ordered by group ID, and the rules of
/// each configured type.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    groups: BTreeMap<GroupId, GroupDef>,
    types: BTreeMap<GroupType, TypeRules>,
}

impl Policy {
    /// Refuses a group ID given twice.
    pub fn new(defs: impl IntoIterator<Item = GroupDef>) -> Result<Policy, GroupError> {
        let mut groups = BTreeMap::new();
        for d in defs {
            if groups.insert(d.id.clone(), d).is_some() {
                return Err(GroupError::Duplicate);
            }
        }
        Ok(Policy {
            groups,
            types: BTreeMap::new(),
        })
    }

    /// The same policy with configured type rules.
    pub fn with_types(mut self, types: BTreeMap<GroupType, TypeRules>) -> Policy {
        self.types = types;
        self
    }

    /// Configured types and their rules.
    pub fn types(&self) -> &BTreeMap<GroupType, TypeRules> {
        &self.types
    }

    /// A type's rules: configured, or the defaults.
    pub fn rules(&self, kind: &GroupType) -> TypeRules {
        self.types.get(kind).copied().unwrap_or_default()
    }

    pub fn get(&self, id: &GroupId) -> Option<&GroupDef> {
        self.groups.get(id)
    }

    pub fn groups(&self) -> impl Iterator<Item = &GroupDef> {
        self.groups.values()
    }

    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    /// A canonical text of the whole policy, the input to its revision
    /// digest: `[[id, label, managerMinGrade, [grade labels...]], ...]`,
    /// `null` for a group that no grade manages.
    pub fn canonical(&self) -> String {
        let mut out = String::from("[");
        for (i, d) in self.groups.values().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('[');
            out.push_str(&quote(d.id.as_str()));
            out.push(',');
            out.push_str(&quote(d.label.as_str()));
            match d.manager_min_grade {
                Some(m) => out.push_str(&format!(",{},[", m.get())),
                None => out.push_str(",null,["),
            }
            for (j, g) in d.grades.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                out.push_str(&quote(g.as_str()));
            }
            out.push(']');
            if !d.plain() {
                out.push_str(&format!(",{},{}", quote(d.kind.as_str()), d.default_duty));
            }
            out.push(']');
        }
        out.push(']');
        if self.types.is_empty() {
            return out;
        }
        // `[groups, [[type, maxMemberships, primary], ...]]` with types.
        let types: Vec<String> = self
            .types
            .iter()
            .map(|(k, r)| {
                format!(
                    "[{},{},{}]",
                    quote(k.as_str()),
                    r.max_memberships(),
                    r.primary
                )
            })
            .collect();
        format!("[{out},[{}]]", types.join(","))
    }
}

/// One step from the stored policy toward the wanted one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyChange {
    /// A group without members leaves the policy (its grades first).
    RemoveGroup(GroupId),
    /// A trailing grade without members leaves its group.
    RemoveGrade { group: GroupId, grade: Grade },
    /// Label, manager threshold, type or default duty of an existing group.
    UpdateGroup {
        group: GroupId,
        label: Label,
        manager_min_grade: Grade,
        kind: GroupType,
        default_duty: bool,
    },
    /// A type's rules, new or changed.
    SetType { kind: GroupType, rules: TypeRules },
    /// A type no longer configured.
    RemoveType(GroupType),
    /// A new group with all its grades.
    AddGroup(GroupDef),
    AddGrade {
        group: GroupId,
        grade: Grade,
        label: Label,
    },
    RelabelGrade {
        group: GroupId,
        grade: Grade,
        label: Label,
    },
}

/// Why the wanted policy cannot be applied: it would drop members.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyRefusal {
    pub group: GroupId,
    /// The grade being removed, or None when the whole group is.
    pub grade: Option<Grade>,
    pub members: u64,
}

impl fmt::Display for PolicyRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.grade {
            Some(g) => write!(
                f,
                "groups.{} grade {} still has {} member(s); reassign them through a migration before removing the grade",
                self.group,
                g.get(),
                self.members
            ),
            None => write!(
                f,
                "groups.{} still has {} member(s); reassign them through a migration before removing the group",
                self.group, self.members
            ),
        }
    }
}

impl std::error::Error for PolicyRefusal {}

/// Members per (group, grade) in the stored world.
pub type Occupancy = BTreeMap<(GroupId, Grade), u64>;

/// The changes that turn `stored` into `wanted`, removals first. Refuses
/// the first (by group, then grade) removal that would drop members.
pub fn plan(
    stored: &Policy,
    wanted: &Policy,
    occupied: &Occupancy,
) -> Result<Vec<PolicyChange>, PolicyRefusal> {
    let members = |group: &GroupId, grade: Grade| -> u64 {
        occupied.get(&(group.clone(), grade)).copied().unwrap_or(0)
    };
    let mut removals = Vec::new();
    let mut additions = Vec::new();
    for old in stored.groups() {
        let Some(new) = wanted.get(&old.id) else {
            let total: u64 = (0..old.grades.len())
                .filter_map(|g| Grade::new(g as u32).ok())
                .map(|g| members(&old.id, g))
                .sum();
            if total > 0 {
                return Err(PolicyRefusal {
                    group: old.id.clone(),
                    grade: None,
                    members: total,
                });
            }
            removals.push(PolicyChange::RemoveGroup(old.id.clone()));
            continue;
        };
        for n in new.grades.len()..old.grades.len() {
            let Ok(grade) = Grade::new(n as u32) else {
                continue;
            };
            let held = members(&old.id, grade);
            if held > 0 {
                return Err(PolicyRefusal {
                    group: old.id.clone(),
                    grade: Some(grade),
                    members: held,
                });
            }
            removals.push(PolicyChange::RemoveGrade {
                group: old.id.clone(),
                grade,
            });
        }
        if new.label != old.label
            || new.stored_manager() != old.stored_manager()
            || new.kind != old.kind
            || new.default_duty != old.default_duty
        {
            additions.push(PolicyChange::UpdateGroup {
                group: new.id.clone(),
                label: new.label.clone(),
                manager_min_grade: new.stored_manager(),
                kind: new.kind.clone(),
                default_duty: new.default_duty,
            });
        }
        for (n, label) in new.grades.iter().enumerate() {
            let Ok(grade) = Grade::new(n as u32) else {
                continue;
            };
            match old.grades.get(n) {
                Some(l) if l == label => {}
                Some(_) => additions.push(PolicyChange::RelabelGrade {
                    group: new.id.clone(),
                    grade,
                    label: label.clone(),
                }),
                None => additions.push(PolicyChange::AddGrade {
                    group: new.id.clone(),
                    grade,
                    label: label.clone(),
                }),
            }
        }
    }
    for new in wanted.groups() {
        if stored.get(&new.id).is_none() {
            additions.push(PolicyChange::AddGroup(new.clone()));
        }
    }
    // Type rules first, so groups never name a type without them; removed
    // types last, after the groups that named them changed.
    let set_types = wanted
        .types
        .iter()
        .filter(|(k, r)| stored.types.get(*k) != Some(*r))
        .map(|(k, r)| PolicyChange::SetType {
            kind: k.clone(),
            rules: *r,
        });
    removals.extend(set_types);
    removals.extend(additions);
    removals.extend(
        stored
            .types
            .keys()
            .filter(|k| !wanted.types.contains_key(*k))
            .map(|k| PolicyChange::RemoveType(k.clone())),
    );
    Ok(removals)
}
