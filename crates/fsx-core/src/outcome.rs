// SPDX-License-Identifier: GPL-3.0-only
//! What a command can produce: a terminal receipt, a refusal before
//! execution, or a fault that ends normal processing.

use fsx_types::{ErrorCode, OperationId, ReceiptReason, Sequence};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Committed,
    Declined,
    Cancelled,
}

impl Status {
    pub const fn as_str(self) -> &'static str {
        match self {
            Status::Committed => "committed",
            Status::Declined => "declined",
            Status::Cancelled => "cancelled",
        }
    }

    pub fn parse(text: &str) -> Option<Status> {
        match text {
            "committed" => Some(Status::Committed),
            "declined" => Some(Status::Declined),
            "cancelled" => Some(Status::Cancelled),
            _ => None,
        }
    }
}

/// One terminal outcome of a scoped operation. A committed receipt carries a
/// typed result; a declined or cancelled one carries its reason.
#[derive(Clone, Debug, PartialEq)]
pub struct Receipt {
    pub operation: OperationId,
    pub sequence: Sequence,
    pub status: Status,
    pub reason: Option<ReceiptReason>,
    pub result: Option<serde_json::Value>,
}

impl Receipt {
    /// The wire `value` for this receipt.
    pub fn to_json(&self) -> serde_json::Value {
        let mut v = serde_json::json!({
            "operationId": self.operation.as_str(),
            "status": self.status.as_str(),
            "sequence": self.sequence.to_string(),
        });
        if let Some(result) = &self.result {
            v["result"] = result.clone();
        }
        if let Some(reason) = self.reason {
            v["reason"] = reason.as_str().into();
        }
        v
    }
}

/// A refusal before execution: nothing was written. Never a business decline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub code: ErrorCode,
    pub message: &'static str,
    /// The wait a rate refusal asks for, sent as `retryAfterMs`.
    pub retry_after_ms: Option<u32>,
}

impl Refusal {
    pub const fn new(code: ErrorCode, message: &'static str) -> Refusal {
        Refusal {
            code,
            message,
            retry_after_ms: None,
        }
    }

    /// The same refusal, asking the caller to wait `ms` before retrying.
    pub const fn with_retry_after(mut self, ms: u32) -> Refusal {
        self.retry_after_ms = Some(ms);
        self
    }
}

/// The answer to a scoped operation request.
pub type Answer = Result<Receipt, Refusal>;

/// A failure that leaves the database or the connection in doubt. The
/// executor stops normal processing on any fault.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fault {
    /// A commit failed or was interrupted: the outcome is unknown.
    Uncertain(String),
    /// A constraint or invariant that should never fail did.
    Integrity(String),
    /// The storage could not serve the statement: the disk is full, an I/O
    /// error, out of memory, or the file is locked or read-only.
    /// `condition` is a fixed name such as `disk_full`.
    Storage {
        condition: &'static str,
        detail: String,
    },
    /// The executor itself failed, such as a panic.
    Executor(String),
}

impl Fault {
    /// The public code reported to the caller whose write hit the fault. A
    /// storage condition may strike after a commit (while the view is
    /// republished), so a write is never reported as not performed.
    pub fn code(&self) -> ErrorCode {
        match self {
            Fault::Uncertain(_) | Fault::Storage { .. } | Fault::Executor(_) => {
                ErrorCode::OutcomeUnknown
            }
            Fault::Integrity(_) => ErrorCode::IntegrityFailure,
        }
    }

    /// The failing component, a fixed name for diagnostics.
    pub fn component(&self) -> &'static str {
        match self {
            Fault::Uncertain(_) => "storage.commit",
            Fault::Integrity(_) => "storage.integrity",
            Fault::Storage { condition, .. } => match *condition {
                "disk_full" => "storage.disk_full",
                "busy" => "storage.busy",
                "memory" => "storage.memory",
                "read_only" => "storage.read_only",
                _ => "storage.io",
            },
            Fault::Executor(_) => "executor",
        }
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Fault::Uncertain(m) => write!(f, "uncertain outcome: {m}"),
            Fault::Integrity(m) => write!(f, "integrity fault: {m}"),
            Fault::Storage { condition, detail } => {
                write!(f, "storage unavailable ({condition}): {detail}")
            }
            Fault::Executor(m) => write!(f, "executor failure: {m}"),
        }
    }
}

impl std::error::Error for Fault {}
