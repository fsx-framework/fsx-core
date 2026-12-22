// SPDX-License-Identifier: GPL-3.0-only
//! Opaque identifiers.
//!
//! Tokens are case-sensitive ASCII of 1–64 letters, digits, underscores or
//! hyphens. Eras are 32 lowercase hex digits. An operation ID is
//! `op.<era>.<random>` with 32 lowercase hex digits in each variable part. A
//! world name is a DNS label, because it appears in certificate identities.
//! An operator name is a short lowercase handle, never free text, because it
//! is stored in the immutable audit journal.

use crate::{Reason, TypeError};
use std::fmt;

pub const MAX_TOKEN: usize = 64;
pub const HEX128: usize = 32;
pub const MAX_WORLD: usize = 63;
pub const MAX_OPERATOR: usize = 32;

/// Check an opaque token: 1–64 ASCII letters, digits, underscores or hyphens.
pub fn token(kind: &'static str, text: &str) -> Result<(), TypeError> {
    if text.is_empty() {
        return Err(TypeError::new(kind, Reason::Empty));
    }
    if text.len() > MAX_TOKEN {
        return Err(TypeError::new(kind, Reason::TooLong));
    }
    if !text
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(TypeError::new(kind, Reason::Character));
    }
    Ok(())
}

fn hex128(kind: &'static str, text: &str) -> Result<(), TypeError> {
    if text.len() != HEX128 {
        return Err(TypeError::new(kind, Reason::Format));
    }
    if !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(TypeError::new(kind, Reason::Character));
    }
    Ok(())
}

macro_rules! text_id {
    ($(#[$doc:meta])* $name:ident, $kind:literal, $check:expr) => {
        $(#[$doc])*
        #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            pub const KIND: &'static str = $kind;

            pub fn parse(text: &str) -> Result<Self, TypeError> {
                let check: fn(&'static str, &str) -> Result<(), TypeError> = $check;
                check($kind, text)?;
                Ok($name(text.to_owned()))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "({})"), self.0)
            }
        }
    };
}

text_id!(
    /// Stable account. Never a source, name or reusable slot.
    AccountId,
    "account ID",
    token
);
text_id!(
    /// Stable character.
    CharacterId,
    "character ID",
    token
);
text_id!(
    /// Stable wallet.
    WalletId,
    "wallet ID",
    token
);
text_id!(
    /// Stable container.
    ContainerId,
    "container ID",
    token
);
text_id!(
    /// One bound connection's session.
    SessionId,
    "session ID",
    token
);
text_id!(
    /// One authenticated adapter link.
    LinkId,
    "link ID",
    token
);
text_id!(
    /// One core process lifetime.
    Epoch,
    "epoch",
    token
);
text_id!(
    /// One resource start.
    InstanceId,
    "instance ID",
    token
);
text_id!(
    /// Adapter-created value for one player connection, known before the
    /// bind result. Never recycled.
    ConnectionNonce,
    "connection nonce",
    token
);
text_id!(
    /// A FiveM resource name as the runtime observed it. Receipts are scoped
    /// to it, so it must be a bounded token.
    ResourceName,
    "resource name",
    token
);
text_id!(
    /// Persisted admission namespace for operation IDs.
    EraId,
    "era",
    hex128
);
text_id!(
    /// Installation world. Doubles as a DNS label in certificate names.
    WorldId,
    "world",
    world
);

text_id!(
    /// The person who ran an offline operator command, as a handle such as
    /// `alice` or `ops.night-2`: 1–32 lowercase ASCII letters, digits, `.`,
    /// `_` or `-`, starting with a letter and ending with a letter or digit.
    /// Migration 8 enforces the same shape in `audit_events.operator`.
    OperatorName,
    "operator name",
    handle
);

fn handle(kind: &'static str, text: &str) -> Result<(), TypeError> {
    let b = text.as_bytes();
    let (Some(first), Some(last)) = (b.first(), b.last()) else {
        return Err(TypeError::new(kind, Reason::Empty));
    };
    if b.len() > MAX_OPERATOR {
        return Err(TypeError::new(kind, Reason::TooLong));
    }
    if !b
        .iter()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-'))
    {
        return Err(TypeError::new(kind, Reason::Character));
    }
    if !first.is_ascii_lowercase() || !last.is_ascii_alphanumeric() {
        return Err(TypeError::new(kind, Reason::Format));
    }
    Ok(())
}

fn world(kind: &'static str, text: &str) -> Result<(), TypeError> {
    let b = text.as_bytes();
    if b.is_empty() {
        return Err(TypeError::new(kind, Reason::Empty));
    }
    if b.len() > MAX_WORLD {
        return Err(TypeError::new(kind, Reason::TooLong));
    }
    if !b
        .iter()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
    {
        return Err(TypeError::new(kind, Reason::Character));
    }
    if b[0] == b'-' || b[b.len() - 1] == b'-' {
        return Err(TypeError::new(kind, Reason::Format));
    }
    Ok(())
}

/// Business operation ID `op.<era>.<random>`. It confers no authority.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OperationId(String);

impl OperationId {
    pub const KIND: &'static str = "operation ID";
    const LEN: usize = 3 + HEX128 + 1 + HEX128;

    pub fn parse(text: &str) -> Result<Self, TypeError> {
        let format = TypeError::new(Self::KIND, Reason::Format);
        // ASCII first, so the byte offsets below are character boundaries.
        if !text.is_ascii() || text.len() != Self::LEN || !text.starts_with("op.") {
            return Err(format);
        }
        let (era, random) = text[3..].split_at(HEX128);
        let random = random.strip_prefix('.').ok_or(format)?;
        hex128(Self::KIND, era)?;
        hex128(Self::KIND, random)?;
        Ok(OperationId(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The era that minted this ID.
    pub fn era(&self) -> EraId {
        EraId(self.0[3..3 + HEX128].to_owned())
    }
}

impl fmt::Display for OperationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for OperationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OperationId({})", self.0)
    }
}
