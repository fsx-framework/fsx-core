// SPDX-License-Identifier: GPL-3.0-only
//! Checked numbers.
//!
//! Small values travel as JSON integers from 0 through 2,147,483,647 with
//! narrower domain limits. Sequences, revisions, request IDs and amounts
//! travel as canonical decimal strings, compared as integers, so values above
//! the JavaScript safe-integer range survive every runtime exactly.

use crate::{Reason, TypeError};
use std::fmt;

/// Largest JSON integer accepted on the wire.
pub const MAX_WIRE_INT: u32 = 2_147_483_647;
/// Largest amount or stored balance in minor units.
pub const MAX_AMOUNT: u64 = 9_000_000_000_000;
/// Largest sequence, revision or request ID: the positive signed 64-bit range.
pub const MAX_DECIMAL: u64 = i64::MAX as u64;

/// Parse a canonical decimal string: ASCII digits, no sign, no leading zero
/// except `"0"`, at most `max`.
pub fn parse_decimal(kind: &'static str, text: &str, max: u64) -> Result<u64, TypeError> {
    let b = text.as_bytes();
    if b.is_empty() {
        return Err(TypeError::new(kind, Reason::Empty));
    }
    if !b.iter().all(u8::is_ascii_digit) || (b.len() > 1 && b[0] == b'0') {
        return Err(TypeError::new(kind, Reason::NotCanonical));
    }
    // 20 digits already exceed u64; refuse before parsing.
    if b.len() > 19 {
        return Err(TypeError::new(kind, Reason::OutOfRange));
    }
    let value: u64 = text
        .parse()
        .map_err(|_| TypeError::new(kind, Reason::OutOfRange))?;
    if value > max {
        return Err(TypeError::new(kind, Reason::OutOfRange));
    }
    Ok(value)
}

macro_rules! decimal {
    ($(#[$doc:meta])* $name:ident, $kind:literal, $min:expr, $max:expr) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(u64);

        impl $name {
            pub const KIND: &'static str = $kind;
            pub const MIN: u64 = $min;
            pub const MAX: u64 = $max;

            /// From the canonical decimal wire form.
            pub fn parse(text: &str) -> Result<Self, TypeError> {
                Self::new(parse_decimal($kind, text, Self::MAX)?)
            }

            pub fn new(value: u64) -> Result<Self, TypeError> {
                if !(Self::MIN..=Self::MAX).contains(&value) {
                    return Err(TypeError::new($kind, Reason::OutOfRange));
                }
                Ok($name(value))
            }

            pub const fn get(self) -> u64 {
                self.0
            }
        }

        impl fmt::Display for $name {
            /// The canonical decimal wire form.
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }
    };
}

decimal!(
    /// Durable transaction sequence. Allocated once per new terminal outcome.
    Sequence,
    "sequence",
    1,
    MAX_DECIMAL
);
decimal!(
    /// View revision.
    ViewRev,
    "revision",
    1,
    MAX_DECIMAL
);
decimal!(
    /// Link-local request ID, strictly increasing, never reused on a link.
    RequestId,
    "request ID",
    1,
    MAX_DECIMAL
);
decimal!(
    /// Positive amount in minor units, as accepted on input.
    Amount,
    "amount",
    1,
    MAX_AMOUNT
);
decimal!(
    /// Stored player or merchant balance in minor units.
    Balance,
    "balance",
    0,
    MAX_AMOUNT
);

macro_rules! small {
    ($(#[$doc:meta])* $name:ident, $kind:literal, $min:expr, $max:expr) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(u32);

        impl $name {
            pub const KIND: &'static str = $kind;
            pub const MIN: u32 = $min;
            pub const MAX: u32 = $max;

            pub fn new(value: u32) -> Result<Self, TypeError> {
                if !(Self::MIN..=Self::MAX).contains(&value) {
                    return Err(TypeError::new($kind, Reason::OutOfRange));
                }
                Ok($name(value))
            }

            pub const fn get(self) -> u32 {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }
    };
}

small!(
    /// A bound player's source. Positive, final after the join handoff.
    FinalSource,
    "source",
    1,
    MAX_WIRE_INT
);
small!(
    /// A connecting player's temporary source. Never accepted where a final
    /// source is required: the types are distinct.
    TempSource,
    "temporary source",
    1,
    MAX_WIRE_INT
);
small!(
    /// Session generation; advances on each selection and logout.
    Generation,
    "generation",
    0,
    MAX_WIRE_INT
);
small!(
    /// Units per purchase or move.
    Quantity,
    "quantity",
    1,
    100
);

impl Generation {
    /// The generation of a fresh binding.
    pub const ZERO: Generation = Generation(0);

    /// The next generation, or `None` at the limit: rotate the session.
    pub fn next(self) -> Option<Generation> {
        Generation::new(self.0.checked_add(1)?).ok()
    }
}
