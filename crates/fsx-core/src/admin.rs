// SPDX-License-Identifier: GPL-3.0-only
//! The storage interface of licences, anti-cheat bans, token matching,
//! character admin, account references and account data. `Storage` requires
//! this trait, and every method has a default, so a storage without these
//! records refuses the calls `UNSUPPORTED`, binds no tokens, finds no account
//! reference and keeps every other path unchanged.
//!
//! Durable methods follow the ordered operation algorithm of `storage.rs`:
//! receipt lookup first, era check, then the business rules, one sequence per
//! new terminal outcome, commit once. A new commit also returns the
//! [`IdentityEvent`] it raised; a stored receipt raises none.

use crate::identity::{BanView, DataEntry};
use crate::outcome::{Answer, Fault, Refusal};
use crate::storage::Scope;
use fsx_domain::admin::{
    BanAny, ChangeLicense, ForceDelete, LicenseId, LicenseRecord, LicenseStatus, Rename, SetSlots,
    Slots, TokenHash,
};
use fsx_domain::data::{DataKey, Namespace};
use fsx_domain::moderation::BanId;
use fsx_types::{AccountId, CharacterId, EraId, ErrorCode};
use serde_json::{Value, json};

/// The character slots of an account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccountSlots {
    pub slots: Slots,
    /// Set for this account alone, not the number of every account.
    pub own: bool,
}

/// An event of the `identity` frame, delivered after its commit:
/// `license.changed` to resources holding `licenses.read`;
/// `character.created` and `character.deleted` to resources holding
/// `character.select` or `character.events`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdentityEvent {
    License {
        character: CharacterId,
        license: LicenseId,
        status: LicenseStatus,
        version: u32,
    },
    Created {
        character: CharacterId,
        slot: u32,
    },
    Deleted {
        character: CharacterId,
        /// Hidden for good by staff or an operator, not soft-deleted.
        hidden: bool,
    },
}

impl IdentityEvent {
    /// The wire form inside an `identity` frame.
    pub fn to_json(&self) -> Value {
        match self {
            IdentityEvent::License {
                character,
                license,
                status,
                version,
            } => json!({
                "event": "license.changed",
                "characterId": character.as_str(),
                "licenseId": license.as_str(),
                "status": status.as_str(),
                "version": version.to_string(),
            }),
            IdentityEvent::Created { character, slot } => json!({
                "event": "character.created",
                "characterId": character.as_str(),
                "slot": slot,
            }),
            IdentityEvent::Deleted { character, hidden } => json!({
                "event": "character.deleted",
                "characterId": character.as_str(),
                "hidden": hidden,
            }),
        }
    }
}

/// One licence as `licenses.list`, `licenses.check` and the projected
/// `licenses` field show it: the stored record and its configured label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LicenseView {
    pub record: LicenseRecord,
    pub label: String,
}

/// `licenses.check`: the active character found, with its licences.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LicenseHolder {
    pub character: CharacterId,
    pub display_name: String,
    pub licenses: Vec<LicenseView>,
}

/// Whose authority a licence change runs under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Authority {
    /// A resource-level call: the resource decides (`licenses.manage`).
    Resource,
    /// An actor's call: whether the actor holds an issuer group of the
    /// licence at its grade now. Without it the change is declined
    /// `POLICY_DENIED`.
    Issuer { allowed: bool },
}

/// What a resource-level ban resolved its target to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BanSubject {
    Character(CharacterId),
    Account(AccountId),
}

fn unsupported() -> Refusal {
    Refusal::new(
        ErrorCode::Unsupported,
        "this storage has no identity administration",
    )
}

pub trait AdminStorage {
    /// The account's redacted reference: an HMAC of its ID under the world's
    /// key. `None` without one.
    fn account_ref(&mut self, account: &AccountId) -> Result<Option<String>, Fault> {
        let _ = account;
        Ok(None)
    }

    /// Record the token digests a binding presented with its account,
    /// keeping the 16 most recently seen. Not receipted.
    fn bind_tokens(
        &mut self,
        account: &AccountId,
        tokens: &[TokenHash],
        now_ms: i64,
    ) -> Result<(), Fault> {
        let _ = (account, tokens, now_ms);
        Ok(())
    }

    /// A ban in force that stored one of these token digests, when token
    /// matching is on. Writes nothing.
    fn token_ban(&mut self, tokens: &[TokenHash], now_ms: i64) -> Result<Option<BanView>, Fault> {
        let _ = (tokens, now_ms);
        Ok(None)
    }

    /// Mark a character selected at least once: `true` the first time.
    fn mark_loaded(&mut self, character: &CharacterId) -> Result<bool, Fault> {
        let _ = character;
        Ok(false)
    }

    /// The account's character slots.
    fn account_slots(&mut self, account: &AccountId) -> Result<AccountSlots, Fault> {
        let _ = account;
        Ok(AccountSlots {
            slots: Slots::default(),
            own: false,
        })
    }

    /// The character's configured licences, by ID; refused when no licence
    /// is configured, so the view leaves the field out.
    fn licenses(
        &mut self,
        character: &CharacterId,
    ) -> Result<Result<Vec<LicenseView>, Refusal>, Fault> {
        let _ = character;
        Ok(Err(unsupported()))
    }

    /// An active character by public number or ID with its licences, or
    /// `None`. Writes nothing.
    fn license_holder(
        &mut self,
        query: &fsx_domain::profile::Lookup,
    ) -> Result<Result<Option<LicenseHolder>, Refusal>, Fault> {
        let _ = query;
        Ok(Err(unsupported()))
    }

    /// `licenses.issue`, `licenses.suspend` or `licenses.revoke`.
    fn change_license(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &ChangeLicense,
        authority: Authority,
        now_ms: i64,
    ) -> Result<(Answer, Option<IdentityEvent>), Fault> {
        let _ = (scope, era, input, authority, now_ms);
        Ok((Err(unsupported()), None))
    }

    /// `moderation.banAny` against its resolved subject, as `ban`.
    fn ban_any(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &BanAny,
        subject: &BanSubject,
        ban: &BanId,
        now_ms: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, subject, ban, now_ms);
        Ok(Err(unsupported()))
    }

    /// `character.rename`; `selected` tells whether it has a view now.
    fn rename(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &Rename,
        selected: bool,
        now_ms: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, selected, now_ms);
        Ok(Err(unsupported()))
    }

    /// `character.forceDelete`: the answer and, for a new hide, its event.
    fn force_delete(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &ForceDelete,
        selected: bool,
        now_ms: i64,
    ) -> Result<(Answer, Option<IdentityEvent>), Fault> {
        let _ = (scope, era, input, selected, now_ms);
        Ok((Err(unsupported()), None))
    }

    /// `character.setSlots`.
    fn set_slots(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &SetSlots,
        now_ms: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, now_ms);
        Ok(Err(unsupported()))
    }

    /// Up to `limit` keys of an account's namespace above `after`, in key
    /// order, only `keys` when given. Writes nothing.
    fn account_data_entries(
        &mut self,
        account: &AccountId,
        namespace: &Namespace,
        keys: Option<&[DataKey]>,
        after: Option<&DataKey>,
        limit: usize,
    ) -> Result<Result<Vec<DataEntry>, Refusal>, Fault> {
        let _ = (account, namespace, keys, after, limit);
        Ok(Err(unsupported()))
    }

    /// `data.setAccount` for the session's account, in the caller's own
    /// namespace.
    fn account_data_set(
        &mut self,
        scope: &Scope,
        era: &EraId,
        account: &AccountId,
        input: &fsx_domain::data::SetAccountData,
        now_ms: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, account, input, now_ms);
        Ok(Err(unsupported()))
    }
}
