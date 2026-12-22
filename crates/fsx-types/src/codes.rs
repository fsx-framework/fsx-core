// SPDX-License-Identifier: GPL-3.0-only
//! Public error codes and their retry actions. `schemas/wire/codes.json` is
//! the catalog; a test keeps this enum equal to it.

use std::fmt;

/// What a caller may do after an error. Shared by the wire and the SDK.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Retry {
    /// Schema, caller context or module must change before sending.
    Fix,
    /// Denied scope or a different input under the same key.
    Never,
    /// Reacquire a valid handle or reread a versioned view.
    Refresh,
    /// This attempt is known to have performed no mutation.
    Backoff,
    /// Execution remains possible: inspect or settle by the original ID.
    Resolve,
    /// Needs an operator. Never infer that an order is safe to reissue.
    Operator,
}

impl Retry {
    pub const ALL: [Retry; 6] = [
        Retry::Fix,
        Retry::Never,
        Retry::Refresh,
        Retry::Backoff,
        Retry::Resolve,
        Retry::Operator,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Retry::Fix => "fix",
            Retry::Never => "never",
            Retry::Refresh => "refresh",
            Retry::Backoff => "backoff",
            Retry::Resolve => "resolve",
            Retry::Operator => "operator",
        }
    }
}

macro_rules! codes {
    ($($variant:ident = $text:literal => $retry:ident,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum ErrorCode {
            $($variant,)*
        }

        impl ErrorCode {
            pub const ALL: &'static [ErrorCode] = &[$(ErrorCode::$variant,)*];

            pub const fn as_str(self) -> &'static str {
                match self {
                    $(ErrorCode::$variant => $text,)*
                }
            }

            pub const fn retry(self) -> Retry {
                match self {
                    $(ErrorCode::$variant => Retry::$retry,)*
                }
            }

            pub fn parse(text: &str) -> Option<ErrorCode> {
                match text {
                    $($text => Some(ErrorCode::$variant),)*
                    _ => None,
                }
            }
        }
    };
}

codes! {
    InvalidArgument = "INVALID_ARGUMENT" => Fix,
    NotYieldable = "NOT_YIELDABLE" => Fix,
    Unsupported = "UNSUPPORTED" => Fix,
    Forbidden = "FORBIDDEN" => Never,
    IdConflict = "ID_CONFLICT" => Never,
    NoJob = "NO_JOB" => Never,
    PolicyDenied = "POLICY_DENIED" => Never,
    NotReady = "NOT_READY" => Refresh,
    StaleSession = "STALE_SESSION" => Refresh,
    StaleView = "STALE_VIEW" => Refresh,
    StaleCursor = "STALE_CURSOR" => Refresh,
    Overloaded = "OVERLOADED" => Backoff,
    Unavailable = "UNAVAILABLE" => Backoff,
    DeadlineExceeded = "DEADLINE_EXCEEDED" => Backoff,
    OutcomeUnknown = "OUTCOME_UNKNOWN" => Resolve,
    NoReceipt = "NO_RECEIPT" => Resolve,
    HistoryUnavailable = "HISTORY_UNAVAILABLE" => Operator,
    IntegrityFailure = "INTEGRITY_FAILURE" => Operator,
    Incompatible = "INCOMPATIBLE" => Operator,
}

/// Why a terminal receipt is not `committed` (a business refusal, or
/// `CANCELLED` for an explicit settlement).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reason {
    SlotTaken,
    PolicyDenied,
    StateChanged,
    LimitExceeded,
    RecipientUnavailable,
    InsufficientFunds,
    OfferChanged,
    OutOfStock,
    NoCapacity,
    ContainerClosed,
    /// A resource's hourly budget or the world's issuance floor would be exceeded.
    BudgetExceeded,
    Cancelled,
}

impl Reason {
    pub const ALL: [Reason; 12] = [
        Reason::SlotTaken,
        Reason::PolicyDenied,
        Reason::StateChanged,
        Reason::LimitExceeded,
        Reason::RecipientUnavailable,
        Reason::InsufficientFunds,
        Reason::OfferChanged,
        Reason::OutOfStock,
        Reason::NoCapacity,
        Reason::ContainerClosed,
        Reason::BudgetExceeded,
        Reason::Cancelled,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Reason::SlotTaken => "SLOT_TAKEN",
            Reason::PolicyDenied => "POLICY_DENIED",
            Reason::StateChanged => "STATE_CHANGED",
            Reason::LimitExceeded => "LIMIT_EXCEEDED",
            Reason::RecipientUnavailable => "RECIPIENT_UNAVAILABLE",
            Reason::InsufficientFunds => "INSUFFICIENT_FUNDS",
            Reason::OfferChanged => "OFFER_CHANGED",
            Reason::OutOfStock => "OUT_OF_STOCK",
            Reason::NoCapacity => "NO_CAPACITY",
            Reason::ContainerClosed => "CONTAINER_CLOSED",
            Reason::BudgetExceeded => "BUDGET_EXCEEDED",
            Reason::Cancelled => "CANCELLED",
        }
    }

    pub fn parse(text: &str) -> Option<Reason> {
        Reason::ALL.into_iter().find(|r| r.as_str() == text)
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
