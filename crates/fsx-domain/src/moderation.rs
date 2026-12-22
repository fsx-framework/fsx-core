// SPDX-License-Identifier: GPL-3.0-only
//! Staff roles and account bans.
//!
//! `[staff.<role>]` names identifiers such as `license:…` or `discord:…`
//! and a rank from 1 to 100. A ban applies to an account, for a number of
//! minutes or permanently, until it expires or is lifted. A staff tool may
//! ban an account only when the account holds no staff role of the
//! actor's rank or above: no peer and no superior.
//!
//! Identifiers are personal data: their `Debug` forms are redacted and no
//! refusal echoes one.

use crate::profile::json_string;
use fsx_types::{AccountId, CharacterId};
use std::fmt;

pub const MAX_ROLE: usize = 32;
pub const MAX_RANK: u32 = 100;
/// The longest ban: one year in minutes. 0 is permanent.
pub const MAX_BAN_MINUTES: u32 = 525_600;
/// Characters in a ban or unban reason.
pub const MAX_REASON_CHARS: usize = 120;
pub const MAX_REASON_BYTES: usize = 480;
/// Identifiers a `moderation.check` may present, and a role may list.
pub const MAX_IDENTIFIERS: usize = 32;
/// Characters in an identifier's value.
pub const MAX_IDENTIFIER_VALUE: usize = 64;
/// Bans per `moderation.bans` page.
pub const PAGE: usize = 16;
/// Command schema versions recorded in receipts.
pub const BAN_VERSION: &str = "1.0";
pub const UNBAN_VERSION: &str = "1.0";
/// Identifier providers a staff role may name. Others, such as `ip`, are
/// never identity.
pub const PROVIDERS: [&str; 7] = [
    "license", "license2", "discord", "steam", "fivem", "xbl", "live",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputError {
    Role,
    Rank,
    Identifier,
    Reason,
    Duration,
    BanId,
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            InputError::Role => "a staff role is 1-32 of a-z and _",
            InputError::Rank => "rank must be from 1 to 100",
            InputError::Identifier => {
                "an identifier is provider:value with a provider of license, license2, discord, steam, fivem, xbl or live and 1-64 letters or digits"
            }
            InputError::Reason => "reason must be 1-120 characters, trimmed, no control characters",
            InputError::Duration => "durationMinutes must be from 0 (permanent) to 525600",
            InputError::BanId => "banId is ban_ and 16 lowercase hex digits",
        })
    }
}

impl std::error::Error for InputError {}

/// A staff role name: 1–32 of `a-z _`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StaffRole(String);

impl StaffRole {
    pub fn parse(text: &str) -> Result<StaffRole, InputError> {
        let ok = (1..=MAX_ROLE).contains(&text.len())
            && text.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
        if ok {
            Ok(StaffRole(text.to_owned()))
        } else {
            Err(InputError::Role)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Rank(u32);

impl Rank {
    pub fn new(n: u32) -> Result<Rank, InputError> {
        if (1..=MAX_RANK).contains(&n) {
            Ok(Rank(n))
        } else {
            Err(InputError::Rank)
        }
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

/// `provider:value`, case-normalized to lowercase.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StaffIdentifier(String);

impl StaffIdentifier {
    pub fn parse(text: &str) -> Result<StaffIdentifier, InputError> {
        let (provider, value) = text.split_once(':').ok_or(InputError::Identifier)?;
        let ok = PROVIDERS.contains(&provider)
            && (1..=MAX_IDENTIFIER_VALUE).contains(&value.len())
            && value.bytes().all(|b| b.is_ascii_alphanumeric());
        if ok {
            Ok(StaffIdentifier(format!(
                "{provider}:{}",
                value.to_ascii_lowercase()
            )))
        } else {
            Err(InputError::Identifier)
        }
    }

    pub fn provider(&self) -> &str {
        self.0.split_once(':').map_or("", |(p, _)| p)
    }

    pub fn value(&self) -> &str {
        self.0.split_once(':').map_or("", |(_, v)| v)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for StaffIdentifier {
    /// Redacted: a raw identifier is personal data.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "StaffIdentifier({}:<redacted>)", self.provider())
    }
}

/// One configured `[staff.<role>]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaffDef {
    pub role: StaffRole,
    pub rank: Rank,
    pub identifiers: Vec<StaffIdentifier>,
}

/// The roles whose identifiers meet `presented`, by role name, and the
/// highest of their ranks.
pub fn staff_of<'a>(
    staff: &'a [StaffDef],
    presented: &[StaffIdentifier],
) -> (Vec<&'a StaffRole>, Option<Rank>) {
    let mut roles: Vec<&StaffDef> = staff
        .iter()
        .filter(|d| d.identifiers.iter().any(|i| presented.contains(i)))
        .collect();
    roles.sort_by(|a, b| a.role.cmp(&b.role));
    let rank = roles.iter().map(|d| d.rank).max();
    (roles.into_iter().map(|d| &d.role).collect(), rank)
}

/// A staff tool may ban `target` only below the actor's own rank: an
/// account without a staff role always, a staff account only by a higher
/// rank.
pub fn may_ban(actor: Option<Rank>, target: Option<Rank>) -> bool {
    match target {
        None => true,
        Some(t) => actor.is_some_and(|a| a > t),
    }
}

/// A ban or unban reason, shown to the banned player: 1–120 characters,
/// trimmed, no control characters, at most 480 bytes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BanReason(String);

impl BanReason {
    pub fn parse(text: &str) -> Result<BanReason, InputError> {
        let n = text.chars().count();
        let ok = (1..=MAX_REASON_CHARS).contains(&n)
            && text.len() <= MAX_REASON_BYTES
            && text.trim() == text
            && !text.chars().any(char::is_control);
        if ok {
            Ok(BanReason(text.to_owned()))
        } else {
            Err(InputError::Reason)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Minutes from 0 (permanent) to 525,600.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BanDuration(u32);

impl BanDuration {
    pub fn new(minutes: u32) -> Result<BanDuration, InputError> {
        if minutes <= MAX_BAN_MINUTES {
            Ok(BanDuration(minutes))
        } else {
            Err(InputError::Duration)
        }
    }

    pub const fn minutes(self) -> u32 {
        self.0
    }

    /// The Unix millisecond the ban ends, or `None` for permanent.
    pub fn until(self, now_ms: i64) -> Option<i64> {
        (self.0 > 0).then(|| now_ms.saturating_add(i64::from(self.0) * 60_000))
    }
}

/// `ban_` and 16 lowercase hex digits, random and never reused.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BanId(String);

impl BanId {
    pub fn parse(text: &str) -> Result<BanId, InputError> {
        let ok = text.len() == 20
            && text.starts_with("ban_")
            && text[4..]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if ok {
            Ok(BanId(text.to_owned()))
        } else {
            Err(InputError::BanId)
        }
    }

    pub fn from_bits(bits: u64) -> BanId {
        BanId(format!("ban_{bits:016x}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Whether a ban is in force at `now_ms`.
pub fn active(until_ms: Option<i64>, revoked: bool, now_ms: i64) -> bool {
    !revoked && until_ms.is_none_or(|u| now_ms < u)
}

/// Whom a ban names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BanTarget {
    Character(CharacterId),
    Account(AccountId),
}

/// Validated `moderation.ban` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ban {
    pub target: BanTarget,
    pub reason: BanReason,
    pub duration: BanDuration,
}

impl Ban {
    /// The canonical tuple: `["character"|"account", id], reason, minutes`.
    pub fn intent(&self) -> String {
        let (kind, id) = match &self.target {
            BanTarget::Character(c) => ("character", c.as_str()),
            BanTarget::Account(a) => ("account", a.as_str()),
        };
        format!(
            "[\"moderation.ban\",\"{BAN_VERSION}\",[\"{kind}\",\"{id}\"],{},{}]",
            json_string(self.reason.as_str()),
            self.duration.minutes()
        )
    }
}

/// Validated `moderation.unban` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unban {
    pub ban: BanId,
    pub reason: BanReason,
}

impl Unban {
    pub fn intent(&self) -> String {
        format!(
            "[\"moderation.unban\",\"{UNBAN_VERSION}\",\"{}\",{}]",
            self.ban.as_str(),
            json_string(self.reason.as_str())
        )
    }
}
