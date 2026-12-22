// SPDX-License-Identifier: GPL-3.0-only
//! Boundary types shared by every FSX crate.
//!
//! Each value that crosses a trust boundary has its own type, so a temporary
//! source cannot be passed where a final source is required and an amount
//! cannot be confused with a revision. Constructors validate the wire forms
//! and bounds described in `docs/protocol.md`.

pub mod codes;
pub mod ids;
pub mod num;

pub use codes::{ErrorCode, Reason as ReceiptReason, Retry};
pub use ids::{
    AccountId, CharacterId, ConnectionNonce, ContainerId, Epoch, EraId, InstanceId, LinkId,
    OperationId, OperatorName, ResourceName, SessionId, WalletId, WorldId, token as check_token,
};
pub use num::{
    Amount, Balance, FinalSource, Generation, MAX_AMOUNT, MAX_WIRE_INT, Quantity, RequestId,
    Sequence, TempSource, ViewRev,
};

use std::fmt;

/// Why a value was refused. Carries the kind of value, never the input text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypeError {
    pub kind: &'static str,
    pub reason: Reason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Empty,
    TooLong,
    Character,
    Format,
    NotCanonical,
    OutOfRange,
}

impl TypeError {
    pub(crate) const fn new(kind: &'static str, reason: Reason) -> Self {
        TypeError { kind, reason }
    }
}

impl fmt::Display for TypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self.reason {
            Reason::Empty => "is empty",
            Reason::TooLong => "is too long",
            Reason::Character => "contains a character that is not allowed",
            Reason::Format => "has the wrong format",
            Reason::NotCanonical => "is not a canonical decimal string",
            Reason::OutOfRange => "is out of range",
        };
        write!(f, "{} {reason}", self.kind)
    }
}

impl std::error::Error for TypeError {}
