// SPDX-License-Identifier: GPL-3.0-only
//! Identity and selection.
//!
//! An account is bound from exactly one server-observed `license`
//! identifier, validated and case-normalized. Characters live in numbered
//! slots of one account. Creating into a taken slot is a business refusal.

use fsx_types::ReceiptReason;
use std::fmt;

/// Character slots of an account without an override.
pub const DEFAULT_SLOTS: u32 = 4;
/// Most character slots any account may have: the hard cap of a
/// per-account override. A slot number is valid up to it; the account's own
/// number decides at creation.
pub const MAX_SLOTS: u32 = 16;
pub const MAX_NAME_CHARS: usize = 48;
pub const MAX_NAME_BYTES: usize = 192;
/// Hex digits in a FiveM `license` identifier.
pub const LICENSE_HEX: usize = 40;
/// Command schema version for `character.create` receipts.
pub const CREATE_VERSION: &str = "1.0";

/// Why an identity input was refused before execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputError {
    Provider,
    Identifier,
    Slot,
    NameEmpty,
    NameUntrimmed,
    NameTooLong,
    NameControl,
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            InputError::Provider => "provider must be license",
            InputError::Identifier => "identifier must be 40 hex digits",
            InputError::Slot => "slot must be from 1 to 16",
            InputError::NameEmpty => "display name is empty",
            InputError::NameUntrimmed => "display name has leading or trailing space",
            InputError::NameTooLong => "display name exceeds 48 characters or 192 bytes",
            InputError::NameControl => "display name contains a control character",
        })
    }
}

impl std::error::Error for InputError {}

/// A server-observed account identifier: provider and normalized value.
/// Raw identifiers stay inside the core; they never enter projections,
/// diagnostics or replies.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Identifier {
    provider: &'static str,
    value: String,
}

impl Identifier {
    /// Validate `provider` and `value`. Only `license` is accepted in the
    /// reference profile; its hex value is normalized to lowercase. No other
    /// identifier (license2, IP, name) is ever merged into an account.
    pub fn license(provider: &str, value: &str) -> Result<Identifier, InputError> {
        if provider != "license" {
            return Err(InputError::Provider);
        }
        if value.len() != LICENSE_HEX || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(InputError::Identifier);
        }
        Ok(Identifier {
            provider: "license",
            value: value.to_ascii_lowercase(),
        })
    }

    pub fn provider(&self) -> &'static str {
        self.provider
    }

    pub fn value(&self) -> &str {
        &self.value
    }
}

impl fmt::Debug for Identifier {
    /// Redacted: a raw identifier is personal data.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Identifier({}:<redacted>)", self.provider)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Slot(u32);

impl Slot {
    pub fn new(n: u32) -> Result<Slot, InputError> {
        if (1..=MAX_SLOTS).contains(&n) {
            Ok(Slot(n))
        } else {
            Err(InputError::Slot)
        }
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

/// A character's display name: valid UTF-8, already trimmed, 1–48 Unicode
/// scalar values, at most 192 bytes, no control characters. Untrimmed input
/// is refused rather than trimmed, so the stored intent equals the input.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DisplayName(String);

impl DisplayName {
    pub fn parse(text: &str) -> Result<DisplayName, InputError> {
        if text.is_empty() {
            return Err(InputError::NameEmpty);
        }
        if text.trim() != text {
            return Err(InputError::NameUntrimmed);
        }
        if text.len() > MAX_NAME_BYTES || text.chars().count() > MAX_NAME_CHARS {
            return Err(InputError::NameTooLong);
        }
        if text.chars().any(char::is_control) {
            return Err(InputError::NameControl);
        }
        Ok(DisplayName(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validated `character.create` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateCharacter {
    pub slot: Slot,
    pub display_name: DisplayName,
}

impl CreateCharacter {
    /// The canonical tuple compared for receipt equality: command, schema
    /// version and inputs in fixed order.
    pub fn intent(&self) -> String {
        // Hand-built JSON array; the display name is escaped as a JSON string.
        let mut name = String::with_capacity(self.display_name.0.len() + 2);
        name.push('"');
        for c in self.display_name.0.chars() {
            match c {
                '"' => name.push_str("\\\""),
                '\\' => name.push_str("\\\\"),
                c => name.push(c),
            }
        }
        name.push('"');
        format!(
            "[\"character.create\",\"{CREATE_VERSION}\",{},{name}]",
            self.slot.get()
        )
    }

    /// Decide against the slots the account already uses. A taken slot is a
    /// business refusal recorded as a declined receipt.
    pub fn plan(&self, used: &[Slot]) -> Result<(), ReceiptReason> {
        if used.contains(&self.slot) {
            return Err(ReceiptReason::SlotTaken);
        }
        Ok(())
    }
}
