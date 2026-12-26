// SPDX-License-Identifier: GPL-3.0-only
//! The character data store and the world data store.
//!
//! Each registered resource owns one namespace, its resource name, per
//! character and one in the world. A character namespace holds at most 64
//! keys and a world namespace 4,096, each of 1–64 characters of
//! `a-z 0-9 . _ -`. A value is a JSON object or array of at most 8 KiB in
//! its canonical encoding, which the boundary computes; this module checks
//! its bounds. Every write names the version it expects: `0` for a key that
//! is absent. Versions come from one counter per namespace, kept per
//! character for character data, so a key deleted and written again never
//! reuses a version.

use crate::profile::json_string;
use fsx_types::{CharacterId, ReceiptReason, ResourceName};
use std::fmt;

/// Bytes of a value's canonical encoding.
pub const MAX_VALUE_BYTES: usize = 8 * 1024;
/// Objects and arrays inside each other in a value, itself included: what a
/// request has room for.
pub const MAX_VALUE_DEPTH: usize = 6;
/// Keys per namespace and character.
pub const MAX_KEYS: usize = 64;
/// Characters in a key.
pub const MAX_KEY: usize = 64;
/// Keys a `data.get` may name, and entries per page.
pub const PAGE: usize = 16;
/// Value bytes per `data.get` page: at least one value always fits.
pub const PAGE_BYTES: usize = 16 * 1024;
/// Command schema version recorded in receipts.
pub const SET_VERSION: &str = "1.0";
/// Keys per world namespace.
pub const MAX_SHARED_KEYS: usize = 4096;
/// Keys a `data.getShared` names.
pub const MAX_SHARED_GET: usize = 32;
/// Keys per `data.listShared` page.
pub const LIST_PAGE: usize = 64;
/// Characters in a `data.listShared` prefix.
pub const MAX_PREFIX: usize = 48;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputError {
    Key,
    Value,
    Version,
    Prefix,
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            InputError::Key => "a key is 1-64 characters of a-z 0-9 . _ -",
            InputError::Value => {
                "a value is a JSON object or array of at most 8 KiB, nested at most 6 deep"
            }
            InputError::Version => "a version is a canonical decimal string",
            InputError::Prefix => "a prefix is 0-48 characters of a-z 0-9 . _ -",
        })
    }
}

impl std::error::Error for InputError {}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DataKey(String);

/// Whether every byte is one a key may hold.
fn key_bytes(b: &[u8]) -> bool {
    b.iter()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-'))
}

impl DataKey {
    pub fn parse(text: &str) -> Result<DataKey, InputError> {
        let b = text.as_bytes();
        let ok = (1..=MAX_KEY).contains(&b.len()) && key_bytes(b);
        if ok {
            Ok(DataKey(text.to_owned()))
        } else {
            Err(InputError::Key)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A `data.listShared` prefix: 0–48 characters of the key rule.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct KeyPrefix(String);

impl KeyPrefix {
    pub fn parse(text: &str) -> Result<KeyPrefix, InputError> {
        let b = text.as_bytes();
        if b.len() <= MAX_PREFIX && key_bytes(b) {
            Ok(KeyPrefix(text.to_owned()))
        } else {
            Err(InputError::Prefix)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The deepest nesting of objects and arrays in a JSON text.
fn nesting(text: &str) -> usize {
    let (mut now, mut most) = (0usize, 0usize);
    let (mut string, mut escaped) = (false, false);
    for b in text.bytes() {
        match b {
            _ if escaped => escaped = false,
            b'\\' if string => escaped = true,
            b'"' => string = !string,
            b'{' | b'[' if !string => {
                now += 1;
                most = most.max(now);
            }
            b'}' | b']' if !string => now = now.saturating_sub(1),
            _ => {}
        }
    }
    most
}

/// A namespace: the resource name that owns it.
pub type Namespace = ResourceName;

/// A value in its canonical JSON encoding: an object or an array of at
/// most 8 KiB, nested at most [`MAX_VALUE_DEPTH`] deep. The boundary parses and re-encodes it; this type only
/// checks the bounds of the result.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DataValue(String);

impl DataValue {
    pub fn from_canonical(text: &str) -> Result<DataValue, InputError> {
        let shape = matches!(
            (text.as_bytes().first(), text.as_bytes().last()),
            (Some(b'{'), Some(b'}')) | (Some(b'['), Some(b']'))
        );
        if shape && text.len() <= MAX_VALUE_BYTES && nesting(text) <= MAX_VALUE_DEPTH {
            Ok(DataValue(text.to_owned()))
        } else {
            Err(InputError::Value)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A key's version: `0` when absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DataVersion(u64);

impl DataVersion {
    pub const ABSENT: DataVersion = DataVersion(0);

    pub fn parse(text: &str) -> Result<DataVersion, InputError> {
        fsx_types::num::parse_decimal("version", text, i64::MAX as u64)
            .map(DataVersion)
            .map_err(|_| InputError::Version)
    }

    pub fn new(n: u64) -> Result<DataVersion, InputError> {
        if n <= i64::MAX as u64 {
            Ok(DataVersion(n))
        } else {
            Err(InputError::Version)
        }
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for DataVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Validated `data.set` input, with the character and namespace resolved:
/// the actor or `characterId`, and always the caller's own namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetData {
    pub character: CharacterId,
    pub namespace: Namespace,
    pub key: DataKey,
    /// `None` deletes.
    pub value: Option<DataValue>,
    pub expected: DataVersion,
}

/// What a `data.set` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Write {
    /// Store the value under this new version.
    Put(DataVersion),
    /// Remove the key; its version becomes 0.
    Delete,
    /// Delete an absent key: nothing changes.
    Nothing,
}

impl SetData {
    /// The canonical tuple: `characterId, namespace, key, expectedVersion,
    /// value` with the value as its canonical text in a JSON string, or
    /// null for a delete.
    pub fn intent(&self) -> String {
        let value = self
            .value
            .as_ref()
            .map_or("null".to_owned(), |v| json_string(v.as_str()));
        format!(
            "[\"data.set\",\"{SET_VERSION}\",\"{}\",\"{}\",\"{}\",\"{}\",{value}]",
            self.character.as_str(),
            self.namespace.as_str(),
            self.key.as_str(),
            self.expected
        )
    }

    /// Decide against the key's `current` version (`None`: absent), the
    /// namespace's live key count and the last version it issued. A stale
    /// expectation is `STATE_CHANGED`; a new key in a full namespace is
    /// `LIMIT_EXCEEDED`.
    pub fn plan(
        &self,
        current: Option<DataVersion>,
        keys: usize,
        last: DataVersion,
    ) -> Result<Write, ReceiptReason> {
        plan_write(
            self.value.is_some(),
            self.expected,
            current,
            (keys, MAX_KEYS),
            last,
        )
    }
}

/// Decide a write against the key's `current` version, the namespace's
/// live and maximum key counts and the last version it issued.
fn plan_write(
    put: bool,
    expected: DataVersion,
    current: Option<DataVersion>,
    (keys, max): (usize, usize),
    last: DataVersion,
) -> Result<Write, ReceiptReason> {
    if current.unwrap_or(DataVersion::ABSENT) != expected {
        return Err(ReceiptReason::StateChanged);
    }
    match (put, current) {
        (false, None) => Ok(Write::Nothing),
        (false, Some(_)) => Ok(Write::Delete),
        (true, None) if keys >= max => Err(ReceiptReason::LimitExceeded),
        (true, _) => last
            .0
            .checked_add(1)
            .and_then(|n| DataVersion::new(n).ok())
            .map(Write::Put)
            .ok_or(ReceiptReason::LimitExceeded),
    }
}

/// Validated `data.setShared` input: always the caller's own world namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetShared {
    pub namespace: Namespace,
    pub key: DataKey,
    /// `None` deletes.
    pub value: Option<DataValue>,
    pub expected: DataVersion,
}

impl SetShared {
    /// The canonical tuple: `namespace, key, expectedVersion, value`, the
    /// value as in [`SetData::intent`].
    pub fn intent(&self) -> String {
        let value = self
            .value
            .as_ref()
            .map_or("null".to_owned(), |v| json_string(v.as_str()));
        format!(
            "[\"data.setShared\",\"{SET_VERSION}\",\"{}\",\"{}\",\"{}\",{value}]",
            self.namespace.as_str(),
            self.key.as_str(),
            self.expected
        )
    }

    /// As [`SetData::plan`], with at most [`MAX_SHARED_KEYS`] keys.
    pub fn plan(
        &self,
        current: Option<DataVersion>,
        keys: usize,
        last: DataVersion,
    ) -> Result<Write, ReceiptReason> {
        plan_write(
            self.value.is_some(),
            self.expected,
            current,
            (keys, MAX_SHARED_KEYS),
            last,
        )
    }
}

/// Validated `data.setAccount` input: the session's account, always the
/// caller's own namespace, with the character store's limits (64 keys of at
/// most 8 KiB).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetAccountData {
    pub namespace: Namespace,
    pub key: DataKey,
    /// `None` deletes.
    pub value: Option<DataValue>,
    pub expected: DataVersion,
}

impl SetAccountData {
    /// The canonical tuple: `namespace, key, expectedVersion, value`, the
    /// value as in [`SetData::intent`]. The account is the receipt's own.
    pub fn intent(&self) -> String {
        let value = self
            .value
            .as_ref()
            .map_or("null".to_owned(), |v| json_string(v.as_str()));
        format!(
            "[\"data.setAccount\",\"{SET_VERSION}\",\"{}\",\"{}\",\"{}\",{value}]",
            self.namespace.as_str(),
            self.key.as_str(),
            self.expected
        )
    }

    /// As [`SetData::plan`].
    pub fn plan(
        &self,
        current: Option<DataVersion>,
        keys: usize,
        last: DataVersion,
    ) -> Result<Write, ReceiptReason> {
        plan_write(
            self.value.is_some(),
            self.expected,
            current,
            (keys, MAX_KEYS),
            last,
        )
    }
}
