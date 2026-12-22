// SPDX-License-Identifier: GPL-3.0-only
//! Live group state and indexes for ready characters.
//!
//! Duty is session-only: it starts at the job group's `default_duty` (off
//! unless configured), applies to the current primary of type `job` only, and
//! resets to that default when the job or its grade changes; it ends when the
//! view leaves. The roster also keeps a ready-member set per group and an
//! on-duty set per primary group, updated in the same step as the state, so
//! counts read set sizes. Counts cover ready players only and never authorize
//! a mutation: a view under repair is suspended, out of both indexes, while
//! its group state keeps following commits; resuming puts it back with its
//! duty. The view revision lives in the projection (`crate::projection`): the
//! roster holds no revision of its own.

use crate::outcome::Refusal;
use crate::storage::GroupState;
use fsx_domain::groups::{Grade, GroupId};
use fsx_types::{CharacterId, ErrorCode};
use std::collections::{BTreeSet, HashMap, HashSet};

/// The live group state of one ready character.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupView {
    pub duty: bool,
    pub state: GroupState,
}

impl GroupView {
    fn job(&self) -> Option<(GroupId, Grade)> {
        self.state.job().map(|m| (m.group.clone(), m.grade))
    }

    /// Where duty starts or resets to: the job group's default duty.
    fn default_duty(state: &GroupState) -> bool {
        state.job().is_some_and(|m| m.default_duty)
    }
}

#[derive(Debug, Default)]
pub struct Roster {
    views: HashMap<CharacterId, GroupView>,
    members: HashMap<GroupId, BTreeSet<CharacterId>>,
    on_duty: HashMap<GroupId, BTreeSet<CharacterId>>,
    /// Views under repair: kept, but out of both indexes.
    suspended: HashSet<CharacterId>,
}

impl Roster {
    /// A character becomes ready, at its job's default duty.
    pub fn enter(&mut self, character: &CharacterId, state: GroupState) {
        self.leave(character);
        let view = GroupView {
            duty: GroupView::default_duty(&state),
            state,
        };
        self.index(character, &view);
        self.views.insert(character.clone(), view);
    }

    /// The character's view leaves: logout, a new selection or a close.
    pub fn leave(&mut self, character: &CharacterId) {
        let Some(view) = self.views.remove(character) else {
            return;
        };
        if !self.suspended.remove(character) {
            self.unindex(character, &view);
        }
    }

    /// The view is being repaired: out of the indexes, state kept.
    pub fn suspend(&mut self, character: &CharacterId) {
        if let Some(view) = self.views.get(character)
            && self.suspended.insert(character.clone())
        {
            let view = view.clone();
            self.unindex(character, &view);
        }
    }

    /// The repaired view is ready again: back in the indexes, with duty.
    pub fn resume(&mut self, character: &CharacterId) {
        if self.suspended.remove(character)
            && let Some(view) = self.views.get(character)
        {
            let view = view.clone();
            self.index(character, &view);
        }
    }

    fn index(&mut self, character: &CharacterId, view: &GroupView) {
        for m in &view.state.memberships {
            self.members
                .entry(m.group.clone())
                .or_default()
                .insert(character.clone());
        }
        if view.duty
            && let Some((group, _)) = view.job()
        {
            self.on_duty
                .entry(group)
                .or_default()
                .insert(character.clone());
        }
    }

    fn unindex(&mut self, character: &CharacterId, view: &GroupView) {
        for m in &view.state.memberships {
            remove_from(&mut self.members, &m.group, character);
        }
        if view.duty
            && let Some((group, _)) = view.job()
        {
            remove_from(&mut self.on_duty, &group, character);
        }
    }

    pub fn view(&self, character: &CharacterId) -> Option<&GroupView> {
        self.views.get(character)
    }

    /// Install the committed durable state for a ready character. A changed
    /// job group or job grade resets duty to the job's default. Returns
    /// whether the job changed. Offline characters are not in the roster; their next view
    /// reads storage.
    pub fn reconcile(&mut self, character: &CharacterId, state: GroupState) -> bool {
        let Some(old) = self.views.get(character).cloned() else {
            return false;
        };
        let indexed = !self.suspended.contains(character);
        if indexed {
            self.unindex(character, &old);
        }
        let mut view = GroupView {
            duty: old.duty,
            state,
        };
        let changed = view.job() != old.job();
        if changed {
            view.duty = GroupView::default_duty(&view.state);
        }
        if indexed {
            self.index(character, &view);
        }
        self.views.insert(character.clone(), view);
        changed
    }

    /// Set duty for the current primary. `NOT_READY` for a character
    /// without a view, `NO_JOB` without a primary. Setting the value it
    /// already has changes nothing. The caller checks the view revision
    /// first. Returns whether duty changed.
    pub fn set_duty(&mut self, character: &CharacterId, enabled: bool) -> Result<bool, Refusal> {
        let view = self.views.get_mut(character).ok_or(Refusal::new(
            ErrorCode::NotReady,
            "the character is not ready",
        ))?;
        let Some((group, _)) = view.job() else {
            return Err(Refusal::new(ErrorCode::NoJob, "no primary job"));
        };
        if view.duty == enabled {
            return Ok(false);
        }
        view.duty = enabled;
        if self.suspended.contains(character) {
            return Ok(true);
        }
        if enabled {
            self.on_duty
                .entry(group)
                .or_default()
                .insert(character.clone());
        } else {
            remove_from(&mut self.on_duty, &group, character);
        }
        Ok(true)
    }

    /// Ready members of `group`, or those on duty for it as their primary.
    pub fn count(&self, group: &GroupId, duty_only: bool) -> usize {
        let index = if duty_only {
            &self.on_duty
        } else {
            &self.members
        };
        index.get(group).map_or(0, BTreeSet::len)
    }

    /// Slow check that every index equals what the views imply.
    pub fn verify(&self) -> Result<(), String> {
        let mut members: HashMap<GroupId, BTreeSet<CharacterId>> = HashMap::new();
        let mut on_duty: HashMap<GroupId, BTreeSet<CharacterId>> = HashMap::new();
        for (c, v) in &self.views {
            if v.duty && v.job().is_none() {
                return Err(format!("{c} is on duty without a job"));
            }
            if self.suspended.contains(c) {
                continue;
            }
            for m in &v.state.memberships {
                members
                    .entry(m.group.clone())
                    .or_default()
                    .insert(c.clone());
            }
            match (v.duty, v.job()) {
                (true, Some((g, _))) => {
                    on_duty.entry(g).or_default().insert(c.clone());
                }
                (true, None) => return Err(format!("{c} is on duty without a job")),
                (false, _) => {}
            }
        }
        if members != self.members {
            return Err("membership index differs from the views".into());
        }
        if on_duty != self.on_duty {
            return Err("duty index differs from the views".into());
        }
        if self.suspended.iter().any(|c| !self.views.contains_key(c)) {
            return Err("a suspended character has no view".into());
        }
        Ok(())
    }
}

/// Remove `character` from `index[group]`, dropping an emptied set.
fn remove_from(
    index: &mut HashMap<GroupId, BTreeSet<CharacterId>>,
    group: &GroupId,
    character: &CharacterId,
) {
    if let Some(set) = index.get_mut(group) {
        set.remove(character);
        if set.is_empty() {
            index.remove(group);
        }
    }
}
