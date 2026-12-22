// SPDX-License-Identifier: GPL-3.0-only
//! The server projection.
//!
//! Each selected character has one view for its session generation, with
//! one revision that starts at 1 with the snapshot. The view holds
//! `profile` and, for each enabled module, `job` (the primary group with
//! session duty) and `groups` (every membership with its grade, ordered by
//! group ID), `balance` (minor units as a canonical decimal string) and
//! `inventory` (bag occupancy) and `status` (needs such as hunger, as
//! stored values that clients derive between changes), and `session`
//! (where the character was and whether it is dead), and with configured
//! group types `primaries` (the primary group of each type, kept per type),
//! and with configured licences `licenses`. The profile also carries the
//! character's profile details, public numbers and playtime, fixed for the
//! generation. An absent optional value is an explicit `null`, never a
//! missing key; a disabled module's field is not in the view at all.
//!
//! After a command commits, the executor rebuilds the affected views from
//! authoritative state. A view whose values changed advances exactly one
//! revision and yields one [`Update`]; an unchanged view yields nothing, so
//! a retried command that returns its stored receipt publishes nothing.
//! Updates of one command form one atomic [`Batch`] in executor order.

use crate::identity::{ProfileDetails, SessionView};
use crate::storage::{BagSummary, CharacterSummary, GroupState, StatusValue};
use fsx_domain::economy::WalletState;
use fsx_types::{CharacterId, Generation, SessionId};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

pub const PROFILE: &str = "profile";
pub const JOB: &str = "job";
pub const GROUPS: &str = "groups";
pub const BALANCE: &str = "balance";
pub const INVENTORY: &str = "inventory";
pub const STATUS: &str = "status";
pub const SESSION: &str = "session";
/// Every account kind's balance, with the economy module.
pub const ACCOUNTS: &str = "accounts";
/// The primary group of each type, with configured types.
pub const PRIMARIES: &str = "primaries";
/// The character's licences, with configured licences.
pub const LICENSES: &str = "licenses";
/// Every projected field, in snapshot order.
pub const FIELDS: [&str; 10] = [
    PROFILE, JOB, GROUPS, BALANCE, INVENTORY, STATUS, SESSION, ACCOUNTS, PRIMARIES, LICENSES,
];

/// A set of projected fields: the fields a commit may have changed.
/// A refresh rereads only these, plus any a view holds pending; a field
/// outside the set keeps its installed value, which is current because every
/// write to its source names it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Fields(u16);

impl Fields {
    pub const NONE: Fields = Fields(0);
    pub const PROFILE: Fields = Fields(1 << 0);
    pub const JOB: Fields = Fields(1 << 1);
    pub const GROUPS: Fields = Fields(1 << 2);
    pub const BALANCE: Fields = Fields(1 << 3);
    pub const INVENTORY: Fields = Fields(1 << 4);
    pub const STATUS: Fields = Fields(1 << 5);
    pub const SESSION: Fields = Fields(1 << 6);
    pub const ACCOUNTS: Fields = Fields(1 << 7);
    pub const PRIMARIES: Fields = Fields(1 << 8);
    pub const LICENSES: Fields = Fields(1 << 9);
    /// Every field: activation, and any write without a narrower set.
    pub const ALL: Fields = Fields((1 << FIELDS.len()) - 1);
    /// What a money movement changes: the default balance and the kinds.
    pub const MONEY: Fields = Fields(Fields::BALANCE.0 | Fields::ACCOUNTS.0);
    /// What a group change can change: the job, the memberships and the
    /// primary of each group type.
    pub const ROSTER: Fields = Fields(Fields::JOB.0 | Fields::GROUPS.0 | Fields::PRIMARIES.0);

    /// The set holding the field called `name`, if it is a projected field.
    pub fn named(name: &str) -> Option<Fields> {
        FIELDS
            .iter()
            .position(|f| *f == name)
            .map(|i| Fields(1 << i))
    }

    /// The fields read from the same source as `name`, which a fresh read
    /// of it rereads together: `balance` and `accounts` (the wallets),
    /// `job`, `groups` and `primaries` (the group state), otherwise the field alone.
    /// Every field for a name that is not projected.
    pub fn source_of(name: &str) -> Fields {
        match Fields::named(name) {
            Some(f) if Fields::MONEY.0 & f.0 != 0 => Fields::MONEY,
            Some(f) if Fields::ROSTER.0 & f.0 != 0 => Fields::ROSTER,
            Some(f) => f,
            None => Fields::ALL,
        }
    }

    /// Whether the set holds the field called `name`.
    pub fn has(self, name: &str) -> bool {
        Fields::named(name).is_some_and(|f| self.0 & f.0 != 0)
    }

    pub const fn union(self, other: Fields) -> Fields {
        Fields(self.0 | other.0)
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl std::ops::BitOr for Fields {
    type Output = Fields;

    fn bitor(self, other: Fields) -> Fields {
        self.union(other)
    }
}

/// The revision a result's caller must see installed before an ordinary
/// live success (`result.requires`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Requires {
    pub session: SessionId,
    pub generation: Generation,
    pub rev: u64,
}

/// One view's step from `base_rev` to `rev = base_rev + 1`: replacement
/// components in `set` and fields that became `null` in `remove`.
#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    pub session: SessionId,
    pub generation: Generation,
    pub base_rev: u64,
    pub rev: u64,
    pub set: Map<String, Value>,
    pub remove: Vec<String>,
}

impl Update {
    /// The wire form inside a `changes` frame.
    pub fn to_json(&self) -> Value {
        json!({
            "sessionId": self.session.as_str(),
            "generation": self.generation.get(),
            "baseRev": self.base_rev.to_string(),
            "rev": self.rev.to_string(),
            "set": self.set,
            "remove": self.remove,
        })
    }

    /// Changed field names, set before removed.
    pub fn fields(&self) -> impl Iterator<Item = &str> {
        self.set
            .keys()
            .map(String::as_str)
            .chain(self.remove.iter().map(String::as_str))
    }
}

/// The updates of one command, in executor order. Never empty when sent.
pub type Batch = Vec<Update>;

/// One selected character's projected view.
#[derive(Clone, Debug, PartialEq)]
pub struct View {
    pub session: SessionId,
    pub generation: Generation,
    pub rev: u64,
    /// Every projected field of this view, `null` when absent.
    pub fields: Map<String, Value>,
    /// Fields whose sources changed without publishing, such as a
    /// `session.save`: the next refresh of this view rereads them too, so
    /// they show from its next change as before.
    pub(crate) pending: Fields,
}

impl View {
    /// A new view at revision 1.
    pub fn new(session: SessionId, generation: Generation, fields: Map<String, Value>) -> View {
        View {
            session,
            generation,
            rev: 1,
            fields,
            pending: Fields::NONE,
        }
    }

    /// The full view for a `snapshot` frame, with explicit nulls.
    pub fn snapshot(&self) -> Value {
        Value::Object(self.fields.clone())
    }

    /// Install `next` (values for this view's fields; other keys are
    /// ignored). Advances one revision and returns the update when any
    /// value changed; otherwise changes nothing.
    pub fn advance(&mut self, next: &Map<String, Value>) -> Option<Update> {
        let mut set = Map::new();
        let mut remove = Vec::new();
        for (field, old) in &self.fields {
            let Some(new) = next.get(field) else {
                continue;
            };
            if new == old {
                continue;
            }
            if new.is_null() {
                remove.push(field.clone());
            } else {
                set.insert(field.clone(), new.clone());
            }
        }
        if set.is_empty() && remove.is_empty() {
            return None;
        }
        for (field, value) in &set {
            self.fields.insert(field.clone(), value.clone());
        }
        for field in &remove {
            self.fields.insert(field.clone(), Value::Null);
        }
        let base_rev = self.rev;
        self.rev = base_rev.saturating_add(1);
        Some(Update {
            session: self.session.clone(),
            generation: self.generation,
            base_rev,
            rev: self.rev,
            set,
            remove,
        })
    }
}

/// Views of selected characters, loading or ready. A character is selected
/// by at most one session, so the character keys the view.
#[derive(Debug, Default)]
pub struct Projection {
    views: HashMap<CharacterId, View>,
}

impl Projection {
    pub fn insert(&mut self, character: CharacterId, view: View) {
        self.views.insert(character, view);
    }

    pub fn remove(&mut self, character: &CharacterId) {
        self.views.remove(character);
    }

    pub fn get(&self, character: &CharacterId) -> Option<&View> {
        self.views.get(character)
    }

    /// Every character with a view, in no particular order.
    pub fn characters(&self) -> impl Iterator<Item = &CharacterId> {
        self.views.keys()
    }

    pub fn get_mut(&mut self, character: &CharacterId) -> Option<&mut View> {
        self.views.get_mut(character)
    }

    pub fn len(&self) -> usize {
        self.views.len()
    }

    pub fn is_empty(&self) -> bool {
        self.views.is_empty()
    }
}

/// `profile`: character ID and display name, the profile (each value
/// `null` until the character has one), public numbers by kind, playtime
/// in whole seconds (at most 2,147,483,647) and `lastPlayedAt` as a decimal string of Unix
/// milliseconds or `null`.
pub fn profile(summary: &CharacterSummary, details: &ProfileDetails) -> Value {
    let p = details.profile.as_ref();
    let numbers: Map<String, Value> = details
        .numbers
        .iter()
        .map(|(k, v)| (k.as_str().to_owned(), Value::String(v.as_str().to_owned())))
        .collect();
    json!({
        "characterId": summary.id.as_str(),
        "displayName": summary.display_name.as_str(),
        "firstName": p.map(|p| p.first.as_str()),
        "lastName": p.map(|p| p.last.as_str()),
        "birthDate": p.map(|p| p.birth.to_string()),
        "gender": p.map(|p| p.gender.as_str()),
        "nationality": p.and_then(|p| p.nationality.as_ref()).map(|n| n.as_str()),
        "heightCm": p.and_then(|p| p.height).map(|h| h.get()),
        "numbers": numbers,
        // A wire integer: 68 years of play before it saturates.
        "playtimeSeconds": details.playtime_seconds.min(u64::from(fsx_types::MAX_WIRE_INT)),
        "lastPlayedAt": details.last_played_at_ms.map(|t| t.to_string()),
    })
}

/// `session`: `{ position = {x, y, z, heading}, bucket, health, armour,
/// dead, lastStand, updatedAt }`, positions and the heading as canonical
/// decimal strings of metres and degrees, unknown values `null`.
pub fn session(view: &SessionView) -> Value {
    json!({
        "position": view.placement.map(|p| json!({
            "x": p.position.x.to_string(),
            "y": p.position.y.to_string(),
            "z": p.position.z.to_string(),
            "heading": p.heading.to_string(),
        })),
        "bucket": view.bucket.map(|b| b.get()),
        "health": view.health,
        "armour": view.armour,
        "dead": view.dead,
        "lastStand": view.last_stand,
        "updatedAt": view.updated_at_ms.map(|t| t.to_string()),
    })
}

/// `job`: the primary membership of type `job` with its labels, session
/// duty and whether the grade may manage the group (`isBoss`), or `null`
/// without one.
pub fn job(state: &GroupState, duty: bool) -> Value {
    match state.job() {
        Some(m) => json!({
            "groupId": m.group.as_str(),
            "label": m.label.as_str(),
            "grade": m.grade.get(),
            "gradeLabel": m.grade_label.as_str(),
            "duty": duty,
            "isBoss": m.boss(),
        }),
        None => Value::Null,
    }
}

/// `primaries`: the primary group ID of each type that has one, by type.
pub fn primaries(state: &GroupState) -> Value {
    Value::Object(
        state
            .primaries
            .iter()
            .map(|(k, g)| (k.as_str().to_owned(), Value::String(g.as_str().to_owned())))
            .collect(),
    )
}

/// `groups`: every membership as `{groupId, grade}`, ordered by group ID. At
/// most sixteen entries. The adapter derives local membership checks and
/// ready counts from it; labels stay in `job` and `groups.list`, which keeps
/// the view small.
pub fn groups(state: &GroupState) -> Value {
    let mut held: Vec<&crate::storage::Membership> = state.memberships.iter().collect();
    held.sort_by(|a, b| a.group.cmp(&b.group));
    Value::Array(
        held.into_iter()
            .map(|m| json!({"groupId": m.group.as_str(), "grade": m.grade.get()}))
            .collect(),
    )
}

/// `balance`: minor units of the reference currency as a decimal string.
pub fn balance(wallet: &WalletState) -> Value {
    Value::String(wallet.balance.to_string())
}

/// `accounts`: every configured account kind's balance as a signed
/// decimal string of minor units, by kind. The default kind's is also
/// `balance`.
pub fn accounts(balances: &[(fsx_domain::money::AccountKind, i64)]) -> Value {
    Value::Object(
        balances
            .iter()
            .map(|(k, b)| (k.as_str().to_owned(), Value::String(b.to_string())))
            .collect(),
    )
}

/// `inventory`: occupied slots, slot limit, mass and mass limit in grams.
pub fn inventory(bag: &BagSummary) -> Value {
    json!({
        "slotsUsed": bag.slots_used,
        "slotLimit": bag.slot_limit,
        "mass": bag.mass_g,
        "massLimit": bag.mass_limit_g,
    })
}

/// `licenses`: each configured licence the character holds, by ID, as
/// `{ label, status, issuedAt, expiresAt, suspendedUntil, version }`: stored
/// values only, times as decimal strings of Unix milliseconds or `null`.
/// Whether a licence is valid at a moment is derived from them, so time alone
/// never changes the field.
pub fn licenses(list: &[crate::admin::LicenseView]) -> Value {
    Value::Object(
        list.iter()
            .map(|l| {
                let r = &l.record;
                (
                    r.license.as_str().to_owned(),
                    json!({
                        "label": l.label,
                        "status": r.status.as_str(),
                        "issuedAt": r.issued_at_ms.to_string(),
                        "expiresAt": r.expires_at_ms.map(|t| t.to_string()),
                        "suspendedUntil": r.suspended_until_ms.map(|t| t.to_string()),
                        "version": r.version.to_string(),
                    }),
                )
            })
            .collect(),
    )
}

/// `status`: each configured status by ID as `{ value, max, decayPerHour,
/// asOf, active }`: the stored value and the maximum and hourly decay in
/// thousandths, the millisecond the value was stored as a decimal string, and
/// whether decay runs. The value at a later moment `t` is `value -
/// decayPerHour * (t - asOf) / 3600000` while active, clamped to 0 and `max`.
/// Only a stored change moves it: decay alone never changes the field, so it
/// never sends a notice.
pub fn status(values: &[StatusValue]) -> Value {
    let mut out = Map::new();
    for v in values {
        out.insert(
            v.id.as_str().to_owned(),
            json!({
                "value": v.value_milli,
                "max": v.max_milli,
                "decayPerHour": v.decay_milli_per_hour,
                "asOf": v.as_of_ms.to_string(),
                "active": v.active,
            }),
        );
    }
    Value::Object(out)
}
