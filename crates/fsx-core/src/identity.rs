// SPDX-License-Identifier: GPL-3.0-only
//! The storage interface of the identity extensions:
//! profiles and public numbers, soft deletion, playtime, the character data
//! store, session state and moderation, and the world data store. `Storage` requires this trait, and
//! every method has a default, so a storage without these records refuses
//! them `UNSUPPORTED` and keeps every other path unchanged.
//!
//! Each durable method follows the ordered operation algorithm of
//! `storage.rs`: receipt lookup first, era check, then the business rules,
//! one sequence per new terminal outcome, commit once.

use crate::outcome::{Answer, Fault, Refusal};
use crate::storage::Scope;
use fsx_domain::containers::Bucket;
use fsx_domain::data::{DataKey, DataVersion, KeyPrefix, Namespace, SetData, SetShared};
use fsx_domain::identity::{CreateCharacter, DisplayName};
use fsx_domain::moderation::{Ban, BanId, StaffIdentifier, StaffRole, Unban};
use fsx_domain::profile::{DeleteCharacter, Lookup, NumberKind, Profile, PublicNumber, SetProfile};
use fsx_domain::session::{Placement, SaveSession, SetSessionState};
use fsx_types::{AccountId, CharacterId, EraId, ErrorCode};

/// A character's profile details for the projected `profile` field: the
/// profile if it has one, its public numbers by kind, and its playtime.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProfileDetails {
    pub profile: Option<Profile>,
    /// Ordered by kind.
    pub numbers: Vec<(NumberKind, PublicNumber)>,
    /// Selected time stored so far, in whole seconds.
    pub playtime_seconds: u64,
    /// The Unix millisecond the playtime was last stored.
    pub last_played_at_ms: Option<i64>,
}

/// `character.lookup`: an active character's ID, name and numbers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LookupView {
    pub character: CharacterId,
    pub display_name: DisplayName,
    pub numbers: Vec<(NumberKind, PublicNumber)>,
}

/// The projected `session` field: unknown values are `None` until a save
/// records them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionView {
    pub placement: Option<Placement>,
    pub bucket: Option<Bucket>,
    pub health: Option<u32>,
    pub armour: Option<u32>,
    pub dead: bool,
    pub last_stand: bool,
    pub updated_at_ms: Option<i64>,
}

/// One stored key of a namespace, its value in canonical JSON text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataEntry {
    pub key: DataKey,
    pub value: String,
    pub version: DataVersion,
}

/// `character.data` or, without a character, `world.data` after a committed
/// write: the owner and the resources listed for the namespace learn which
/// key changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataEvent {
    /// `None` for a world namespace.
    pub character: Option<CharacterId>,
    pub namespace: Namespace,
    pub key: DataKey,
    /// The key's version now: `0` after a delete.
    pub version: DataVersion,
}

impl DataEvent {
    /// The wire form inside a `data` frame: `characterId` only for a
    /// character's namespace.
    pub fn to_json(&self) -> serde_json::Value {
        let mut v = serde_json::json!({
            "namespace": self.namespace.as_str(),
            "key": self.key.as_str(),
            "version": self.version.to_string(),
        });
        if let Some(c) = &self.character {
            v["characterId"] = c.as_str().into();
        }
        v
    }
}

/// One key of a world namespace as `data.listShared` shows it: its version
/// and the bytes of its value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedKey {
    pub key: DataKey,
    pub version: DataVersion,
    pub size: usize,
}

/// One ban as `moderation.bans` and `moderation.check` show it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BanView {
    pub ban: BanId,
    pub account: AccountId,
    pub reason: String,
    pub created_at_ms: i64,
    /// `None`: permanent.
    pub until_ms: Option<i64>,
    pub revoked_at_ms: Option<i64>,
    /// In force when read.
    pub active: bool,
}

/// `moderation.check`: the account's ban in force, if any, and every
/// staff role whose identifiers the presented ones meet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckView {
    pub ban: Option<BanView>,
    pub staff: Vec<StaffRole>,
}

/// Which bans `moderation.bans` pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BanFilter {
    All,
    Active,
    Inactive,
}

fn unsupported() -> Refusal {
    Refusal::new(
        ErrorCode::Unsupported,
        "this storage has no identity extensions",
    )
}

pub trait IdentityStorage {
    /// The profile, numbers and playtime of a character. Writes nothing.
    fn profile_details(&mut self, character: &CharacterId) -> Result<ProfileDetails, Fault> {
        let _ = character;
        Ok(ProfileDetails::default())
    }

    /// `character.create` with a profile, for the selecting account in
    /// `scope` (schema 1.1).
    fn create_with_profile(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &CreateCharacter,
        profile: &Profile,
        new_character: &CharacterId,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, profile, new_character, now);
        Ok(Err(unsupported()))
    }

    /// `character.setProfile` for the selecting account in `scope`.
    fn set_profile(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &SetProfile,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, now);
        Ok(Err(unsupported()))
    }

    /// `character.delete` for the selecting account in `scope`; `selected`
    /// tells whether the character has a view now.
    fn delete_character(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &DeleteCharacter,
        selected: bool,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, selected, now);
        Ok(Err(unsupported()))
    }

    /// `character.lookup`: an active character by number or ID. Writes
    /// nothing.
    fn lookup(&mut self, query: &Lookup) -> Result<Result<Option<LookupView>, Refusal>, Fault> {
        let _ = query;
        Ok(Err(unsupported()))
    }

    /// The character was selected: its playtime accrues from `now_ms`.
    fn playtime_select(&mut self, character: &CharacterId, now_ms: i64) -> Result<(), Fault> {
        let _ = (character, now_ms);
        Ok(())
    }

    /// The character's selection ended: store the accrued playtime and
    /// `lastPlayedAt`. Idempotent.
    fn playtime_release(&mut self, character: &CharacterId, now_ms: i64) -> Result<(), Fault> {
        let _ = (character, now_ms);
        Ok(())
    }

    /// Whether `character` exists and is active. Writes nothing.
    fn active_character(&mut self, character: &CharacterId) -> Result<bool, Fault> {
        let _ = character;
        Ok(false)
    }

    /// Up to `limit` keys of a namespace with keys above `after`, in key
    /// order, only `keys` when given. Writes nothing.
    fn data_entries(
        &mut self,
        character: &CharacterId,
        namespace: &Namespace,
        keys: Option<&[DataKey]>,
        after: Option<&DataKey>,
        limit: usize,
    ) -> Result<Result<Vec<DataEntry>, Refusal>, Fault> {
        let _ = (character, namespace, keys, after, limit);
        Ok(Err(unsupported()))
    }

    /// `data.set` by the ready character in `scope`: the answer and, for a
    /// new commit that changed a key, its event.
    fn data_set(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &SetData,
        now_ms: i64,
    ) -> Result<(Answer, Option<DataEvent>), Fault> {
        let _ = (scope, era, input, now_ms);
        Ok((Err(unsupported()), None))
    }

    /// Up to `limit` keys of a world namespace above `after`, in key
    /// order, only `keys`. Writes nothing.
    fn shared_entries(
        &mut self,
        namespace: &Namespace,
        keys: &[DataKey],
        after: Option<&DataKey>,
        limit: usize,
    ) -> Result<Result<Vec<DataEntry>, Refusal>, Fault> {
        let _ = (namespace, keys, after, limit);
        Ok(Err(unsupported()))
    }

    /// Up to `limit` keys of a world namespace starting with `prefix` and
    /// above `after`, in key order, with versions and sizes. Writes
    /// nothing.
    fn shared_keys(
        &mut self,
        namespace: &Namespace,
        prefix: &KeyPrefix,
        after: Option<&DataKey>,
        limit: usize,
    ) -> Result<Result<Vec<SharedKey>, Refusal>, Fault> {
        let _ = (namespace, prefix, after, limit);
        Ok(Err(unsupported()))
    }

    /// `data.setShared` by the resource in `scope`: the answer and, for a
    /// new commit that changed a key, its `world.data` event.
    fn shared_set(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &SetShared,
        now_ms: i64,
    ) -> Result<(Answer, Option<DataEvent>), Fault> {
        let _ = (scope, era, input, now_ms);
        Ok((Err(unsupported()), None))
    }

    /// The character's session state for its projected view.
    fn session_view(
        &mut self,
        character: &CharacterId,
    ) -> Result<Result<SessionView, Refusal>, Fault> {
        let _ = character;
        Ok(Err(unsupported()))
    }

    /// `session.save`: last write wins, at most once per 5 s per character
    /// (`OVERLOADED` with `retryAfterMs` otherwise). No receipt.
    fn session_save(
        &mut self,
        character: &CharacterId,
        input: &SaveSession,
        now_ms: i64,
    ) -> Result<Result<i64, Refusal>, Fault> {
        let _ = (character, input, now_ms);
        Ok(Err(unsupported()))
    }

    /// `session.setState` for the ready character in `scope`.
    fn session_set_state(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &SetSessionState,
        now_ms: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, now_ms);
        Ok(Err(unsupported()))
    }

    /// `moderation.ban` by the ready character in `scope`, as `ban` (a
    /// fresh ID; a retry answers with the stored one).
    fn ban(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &Ban,
        ban: &BanId,
        now_ms: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, ban, now_ms);
        Ok(Err(unsupported()))
    }

    /// `moderation.unban` by the ready character in `scope`.
    fn unban(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &Unban,
        now_ms: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, now_ms);
        Ok(Err(unsupported()))
    }

    /// Up to `limit` bans newest first, after `(created_at_ms, ban)`.
    fn bans_page(
        &mut self,
        filter: BanFilter,
        after: Option<(i64, &BanId)>,
        limit: usize,
        now_ms: i64,
    ) -> Result<Result<Vec<BanView>, Refusal>, Fault> {
        let _ = (filter, after, limit, now_ms);
        Ok(Err(unsupported()))
    }

    /// `moderation.check` for the presented identifiers. Writes nothing.
    fn moderation_check(
        &mut self,
        identifiers: &[StaffIdentifier],
        now_ms: i64,
    ) -> Result<Result<CheckView, Refusal>, Fault> {
        let _ = (identifiers, now_ms);
        Ok(Err(unsupported()))
    }
}
