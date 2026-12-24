// SPDX-License-Identifier: GPL-3.0-only
//! Licences, anti-cheat bans, hardware tokens and identity administration.
//!
//! A character holds at most one record per configured licence. Issuing
//! (or renewing) makes it active from now with a fresh expiry; a
//! suspension holds it until a time; a revocation ends it. Records keep
//! stored values only: whether a licence is valid at a moment is derived,
//! so time alone never changes a record or a view.
//!
//! Hardware tokens are hashed twice before they are stored: the adapter
//! sends SHA-256 digests, never a raw token, and the core keys them per
//! world. A [`TokenHash`]'s `Debug` form shows only its first 8 digits.

use crate::groups::StaffReason;
use crate::identity::DisplayName;
use crate::moderation::{BanDuration, BanReason};
use crate::profile::{NamePart, json_string};
use fsx_types::{AccountId, CharacterId, ReceiptReason, SessionId};
use std::fmt;

/// Configured licences at most.
pub const MAX_LICENSES: usize = 32;
/// The longest configured expiry: ten years.
pub const MAX_EXPIRY_DAYS: u32 = 3_650;
/// The longest suspension from now: one year in milliseconds.
pub const MAX_SUSPEND_MS: i64 = 366 * 86_400_000;
/// The hard cap of `identity.character_slots` and of a per-account override.
pub const SLOT_CAP: u32 = crate::identity::MAX_SLOTS;
/// Token digests a connection may present and an account keeps.
pub const MAX_TOKENS: usize = 16;
/// Characters in a `moderation.banAny` evidence string.
pub const MAX_EVIDENCE_CHARS: usize = 512;
const MAX_EVIDENCE_BYTES: usize = 2_048;
/// Command schema versions recorded in receipts.
pub const LICENSE_VERSION: &str = "1.0";
pub const ADMIN_VERSION: &str = "1.0";
pub const BAN_ANY_VERSION: &str = "1.0";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputError {
    License,
    Slots,
    Token,
    Evidence,
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            InputError::License => "a licence ID is 1-32 of a-z 0-9 _ and starts with a letter",
            InputError::Slots => "slots must be from 1 to 16",
            InputError::Token => "a token is a SHA-256 digest: 64 lowercase hex digits",
            InputError::Evidence => {
                "evidence must be 1-512 characters, trimmed, no control characters"
            }
        })
    }
}

impl std::error::Error for InputError {}

/// A configured licence: 1–32 of `a-z 0-9 _`, starting with a letter.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LicenseId(String);

impl LicenseId {
    pub fn parse(text: &str) -> Result<LicenseId, InputError> {
        let b = text.as_bytes();
        let ok = (1..=32).contains(&b.len())
            && b[0].is_ascii_lowercase()
            && b.iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_');
        if ok {
            Ok(LicenseId(text.to_owned()))
        } else {
            Err(InputError::License)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A stored licence's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LicenseStatus {
    Active,
    Suspended,
    Revoked,
}

impl LicenseStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            LicenseStatus::Active => "active",
            LicenseStatus::Suspended => "suspended",
            LicenseStatus::Revoked => "revoked",
        }
    }

    pub fn parse(text: &str) -> Option<LicenseStatus> {
        match text {
            "active" => Some(LicenseStatus::Active),
            "suspended" => Some(LicenseStatus::Suspended),
            "revoked" => Some(LicenseStatus::Revoked),
            _ => None,
        }
    }
}

/// One character's licence as stored: times are Unix milliseconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LicenseRecord {
    pub license: LicenseId,
    pub status: LicenseStatus,
    pub issued_at_ms: i64,
    /// `None`: never expires.
    pub expires_at_ms: Option<i64>,
    /// Set exactly while `status` is suspended.
    pub suspended_until_ms: Option<i64>,
    /// One step per change, from 1.
    pub version: u32,
}

impl LicenseRecord {
    /// What the licence is at `now_ms`: `active`, `suspended`, `expired`
    /// or `revoked`. A suspension whose time has passed no longer holds.
    pub fn effective(&self, now_ms: i64) -> &'static str {
        match self.status {
            LicenseStatus::Revoked => "revoked",
            LicenseStatus::Suspended if self.suspended_until_ms.is_some_and(|u| now_ms < u) => {
                "suspended"
            }
            _ if self.expires_at_ms.is_some_and(|e| now_ms >= e) => "expired",
            _ => "active",
        }
    }

    /// Whether the licence may be relied on at `now_ms`.
    pub fn valid_at(&self, now_ms: i64) -> bool {
        self.effective(now_ms) == "active"
    }
}

/// What a licence change does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LicenseAction {
    /// Issue or renew: active from now, expiring after the configured days.
    Issue {
        expiry_days: Option<u32>,
    },
    /// Hold the licence until this Unix millisecond.
    Suspend {
        until_ms: i64,
    },
    Revoke,
}

impl LicenseAction {
    pub const fn command(self) -> &'static str {
        match self {
            LicenseAction::Issue { .. } => "licenses.issue",
            LicenseAction::Suspend { .. } => "licenses.suspend",
            LicenseAction::Revoke => "licenses.revoke",
        }
    }

    /// The journal's name for the change.
    pub const fn change(self) -> &'static str {
        match self {
            LicenseAction::Issue { .. } => "issued",
            LicenseAction::Suspend { .. } => "suspended",
            LicenseAction::Revoke => "revoked",
        }
    }
}

/// Validated `licenses.issue`, `licenses.suspend` or `licenses.revoke`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeLicense {
    pub character: CharacterId,
    pub license: LicenseId,
    pub action: LicenseAction,
    pub reason: StaffReason,
}

impl ChangeLicense {
    /// The canonical tuple of the caller's inputs only: the configured
    /// expiry is not input, so a changed configuration never makes a retry
    /// conflict with its own receipt.
    pub fn intent(&self) -> String {
        let until = match self.action {
            LicenseAction::Suspend { until_ms } => format!(",\"{until_ms}\""),
            _ => String::new(),
        };
        format!(
            "[\"{}\",\"{LICENSE_VERSION}\",\"{}\",\"{}\"{until},\"{}\"]",
            self.action.command(),
            self.character.as_str(),
            self.license.as_str(),
            self.reason.as_str()
        )
    }

    /// Decide against the character's `current` record at `now_ms`: the
    /// next record, or the reason it is declined. A revocation or
    /// suspension needs a record that is not revoked, and a suspension a
    /// licence that has not expired (`STATE_CHANGED`).
    pub fn plan(
        &self,
        current: Option<&LicenseRecord>,
        now_ms: i64,
    ) -> Result<LicenseRecord, ReceiptReason> {
        let version = match current {
            None => 1,
            Some(c) => c
                .version
                .checked_add(1)
                .ok_or(ReceiptReason::LimitExceeded)?,
        };
        let next = |status, issued, expires, until| LicenseRecord {
            license: self.license.clone(),
            status,
            issued_at_ms: issued,
            expires_at_ms: expires,
            suspended_until_ms: until,
            version,
        };
        match (self.action, current) {
            (LicenseAction::Issue { expiry_days }, _) => {
                let expires = expiry_days
                    .map(|d| now_ms.saturating_add(i64::from(d).saturating_mul(86_400_000)));
                Ok(next(LicenseStatus::Active, now_ms, expires, None))
            }
            (_, None) => Err(ReceiptReason::StateChanged),
            (_, Some(c)) if c.status == LicenseStatus::Revoked => Err(ReceiptReason::StateChanged),
            (LicenseAction::Revoke, Some(c)) => Ok(next(
                LicenseStatus::Revoked,
                c.issued_at_ms,
                c.expires_at_ms,
                None,
            )),
            (LicenseAction::Suspend { until_ms }, Some(c)) => {
                if c.expires_at_ms.is_some_and(|e| now_ms >= e) || until_ms <= c.issued_at_ms {
                    return Err(ReceiptReason::StateChanged);
                }
                Ok(next(
                    LicenseStatus::Suspended,
                    c.issued_at_ms,
                    c.expires_at_ms,
                    Some(until_ms),
                ))
            }
        }
    }
}

/// Whether a suspension's end is acceptable at `now_ms`: in the future
/// and at most a year ahead.
pub fn suspension_in_range(until_ms: i64, now_ms: i64) -> bool {
    until_ms > now_ms && until_ms <= now_ms.saturating_add(MAX_SUSPEND_MS)
}

/// A number of character slots, for every account or for one: 1 to
/// [`SLOT_CAP`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Slots(u32);

/// Without a configured number a character script decides: the hard cap.
impl Default for Slots {
    fn default() -> Slots {
        Slots(SLOT_CAP)
    }
}

impl Slots {
    pub fn new(n: u32) -> Result<Slots, InputError> {
        if (1..=SLOT_CAP).contains(&n) {
            Ok(Slots(n))
        } else {
            Err(InputError::Slots)
        }
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

/// Validated `character.rename` (staff) or `characters rename` (operator).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rename {
    pub character: CharacterId,
    pub display_name: DisplayName,
    /// A new first and last name, for a character with a profile.
    pub names: Option<(NamePart, NamePart)>,
    pub reason: StaffReason,
}

impl Rename {
    pub fn intent(&self) -> String {
        let names = match &self.names {
            Some((f, l)) => format!("[{},{}]", json_string(f.as_str()), json_string(l.as_str())),
            None => "null".into(),
        };
        format!(
            "[\"character.rename\",\"{ADMIN_VERSION}\",\"{}\",{},{names},\"{}\"]",
            self.character.as_str(),
            json_string(self.display_name.as_str()),
            self.reason.as_str()
        )
    }
}

/// Validated `character.forceDelete`: hide the character for good.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForceDelete {
    pub character: CharacterId,
    pub reason: StaffReason,
}

impl ForceDelete {
    pub fn intent(&self) -> String {
        format!(
            "[\"character.forceDelete\",\"{ADMIN_VERSION}\",\"{}\",\"{}\"]",
            self.character.as_str(),
            self.reason.as_str()
        )
    }
}

/// Validated `character.setSlots`: the slots of the character's account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetSlots {
    pub character: CharacterId,
    pub slots: Slots,
    pub reason: StaffReason,
}

impl SetSlots {
    pub fn intent(&self) -> String {
        format!(
            "[\"character.setSlots\",\"{ADMIN_VERSION}\",\"{}\",{},\"{}\"]",
            self.character.as_str(),
            self.slots.get(),
            self.reason.as_str()
        )
    }
}

/// A connection's hardware token as the adapter sends it: the SHA-256
/// digest of the raw token, 64 lowercase hex digits.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TokenHash(String);

impl TokenHash {
    pub fn parse(text: &str) -> Result<TokenHash, InputError> {
        let ok = text.len() == 64
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if ok {
            Ok(TokenHash(text.to_owned()))
        } else {
            Err(InputError::Token)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for TokenHash {
    /// Shortened: a token digest still identifies a device.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TokenHash({}…)", &self.0[..8])
    }
}

/// Free text an anti-cheat attaches to its ban: 1–512 characters, trimmed,
/// no control characters, at most 2 KiB.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Evidence(String);

impl Evidence {
    pub fn parse(text: &str) -> Result<Evidence, InputError> {
        let n = text.chars().count();
        let ok = (1..=MAX_EVIDENCE_CHARS).contains(&n)
            && text.len() <= MAX_EVIDENCE_BYTES
            && text.trim() == text
            && !text.chars().any(char::is_control);
        if ok {
            Ok(Evidence(text.to_owned()))
        } else {
            Err(InputError::Evidence)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Whom a resource-level ban names: a character, an account, or the
/// account bound to a live session (a player still choosing a character).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnyTarget {
    Character(CharacterId),
    Account(AccountId),
    Session(SessionId),
}

/// Validated `moderation.banAny`: a ban without a staff actor, with the
/// anti-cheat's evidence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BanAny {
    pub target: AnyTarget,
    pub reason: BanReason,
    pub duration: BanDuration,
    pub evidence: Evidence,
}

impl BanAny {
    pub fn intent(&self) -> String {
        let (kind, id) = match &self.target {
            AnyTarget::Character(c) => ("character", c.as_str()),
            AnyTarget::Account(a) => ("account", a.as_str()),
            AnyTarget::Session(s) => ("session", s.as_str()),
        };
        format!(
            "[\"moderation.banAny\",\"{BAN_ANY_VERSION}\",[\"{kind}\",\"{id}\"],{},{},{}]",
            json_string(self.reason.as_str()),
            self.duration.minutes(),
            json_string(self.evidence.as_str())
        )
    }
}
