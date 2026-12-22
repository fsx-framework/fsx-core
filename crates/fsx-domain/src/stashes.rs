// SPDX-License-Identifier: GPL-3.0-only
//! Runtime stashes: stashes a resource defines and removes while the core
//! runs, such as housing and gang stashes. A runtime stash is one shared
//! container with an ID, a label, limits and an owner: no one (the resource
//! checks reach), one character, or the members of a group at a minimum grade
//! (optionally on duty). It belongs to the resource that defined it, which
//! alone may change or remove it.

use crate::containers::StashId;
use crate::inventory::{ContainerLimits, Label};
use crate::shop::Requirement;
use fsx_types::{CharacterId, ReceiptReason};

/// Command schema versions recorded in receipts.
pub const DEFINE_VERSION: &str = "1.0";
pub const REMOVE_VERSION: &str = "1.0";
/// Bounds and default of `[resources.<name>] stash_limit`: runtime stashes
/// one resource may hold defined at once.
pub const MAX_STASH_LIMIT: u32 = 4096;
pub const DEFAULT_STASH_LIMIT: u32 = 64;

/// Who may open a runtime stash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeOwner {
    /// Anyone the resource lets reach it.
    None,
    /// One character.
    Character(CharacterId),
    /// Members of a group at a minimum grade, optionally on duty.
    Group(Requirement),
}

impl RuntimeOwner {
    fn intent(&self) -> String {
        match self {
            RuntimeOwner::None => "null".into(),
            RuntimeOwner::Character(c) => format!("{{\"characterId\":\"{}\"}}", c.as_str()),
            RuntimeOwner::Group(r) => format!(
                "{{\"groupId\":\"{}\",\"minGrade\":{},\"onDuty\":{}}}",
                r.group.as_str(),
                r.min_grade.get(),
                r.on_duty
            ),
        }
    }
}

/// A stored stash's facts a definition is decided against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StashFacts {
    /// The defining resource: `None` for a configured stash.
    pub resource: Option<String>,
    pub removed: bool,
    pub holds_items: bool,
    pub owner: RuntimeOwner,
    /// Every container of it fits the new limits.
    pub fits: bool,
}

/// Validated `stash.define` input: a new runtime stash, or a changed
/// definition of the caller's own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefineStash {
    pub stash: StashId,
    pub label: Label,
    pub limits: ContainerLimits,
    pub owner: RuntimeOwner,
}

impl DefineStash {
    pub fn intent(&self) -> String {
        format!(
            "[\"stash.define\",\"{DEFINE_VERSION}\",\"{}\",{},{},{},{}]",
            self.stash.as_str(),
            serde_json::Value::from(self.label.as_str()),
            self.limits.slot_limit(),
            self.limits.mass_limit_g(),
            self.owner.intent()
        )
    }

    /// Decide against the stored stash, if any, and how many live runtime
    /// stashes the resource holds: `POLICY_DENIED` for a configured stash
    /// or another resource's; `LIMIT_EXCEEDED` for a new one past `limit`
    /// or limits below what it holds; `STATE_CHANGED` for an owner change
    /// while it holds items.
    pub fn plan(
        &self,
        resource: &str,
        stored: Option<&StashFacts>,
        live: u32,
        limit: u32,
    ) -> Result<(), ReceiptReason> {
        let Some(s) = stored else {
            return if live >= limit {
                Err(ReceiptReason::LimitExceeded)
            } else {
                Ok(())
            };
        };
        if s.resource.as_deref() != Some(resource) {
            return Err(ReceiptReason::PolicyDenied);
        }
        if s.removed && live >= limit {
            return Err(ReceiptReason::LimitExceeded);
        }
        if !s.fits {
            return Err(ReceiptReason::LimitExceeded);
        }
        if s.holds_items && s.owner != self.owner {
            return Err(ReceiptReason::StateChanged);
        }
        Ok(())
    }
}

/// Validated `stash.remove` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoveStash {
    pub stash: StashId,
}

impl RemoveStash {
    pub fn intent(&self) -> String {
        format!(
            "[\"stash.remove\",\"{REMOVE_VERSION}\",\"{}\"]",
            self.stash.as_str()
        )
    }

    /// `POLICY_DENIED` for a configured stash or another resource's,
    /// `STATE_CHANGED` for one already removed or still holding items.
    pub fn plan(&self, resource: &str, stored: &StashFacts) -> Result<(), ReceiptReason> {
        if stored.resource.as_deref() != Some(resource) {
            return Err(ReceiptReason::PolicyDenied);
        }
        if stored.removed || stored.holds_items {
            return Err(ReceiptReason::StateChanged);
        }
        Ok(())
    }
}
