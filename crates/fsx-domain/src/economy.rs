// SPDX-License-Identifier: GPL-3.0-only
//! Money.
//!
//! One configured currency in integer minor units. A transfer debits the
//! actor's wallet and credits a stable recipient in one balanced
//! transaction. Only an audited opening may draw on the clearing wallet,
//! which alone can go negative, down to a configured floor. Every
//! computation is checked; a plan is either whole or refused.

use crate::money::{AccountKind, TRANSFER_KIND_VERSION};
use fsx_types::{Amount, Balance, CharacterId};
use std::fmt;

/// Command schema version for `money.transfer` receipts.
pub const TRANSFER_VERSION: &str = "1.0";

/// Why a money input was refused before execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputError {
    Currency,
    Reason,
    SelfTransfer,
    Floor,
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            InputError::Currency => "currency must be three uppercase ASCII letters",
            InputError::Reason => "reason must be gift",
            InputError::SelfTransfer => "a character cannot transfer to itself",
            InputError::Floor => "clearing floor must be 0 or a negative decimal string",
        })
    }
}

impl std::error::Error for InputError {}

/// A configured currency code: three uppercase ASCII letters.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Currency([u8; 3]);

impl Currency {
    pub fn parse(text: &str) -> Result<Currency, InputError> {
        match text.as_bytes() {
            [a, b, c] if [a, b, c].iter().all(|x| x.is_ascii_uppercase()) => {
                Ok(Currency([*a, *b, *c]))
            }
            _ => Err(InputError::Currency),
        }
    }

    pub fn as_str(&self) -> &str {
        // Validated ASCII, so this never falls back.
        std::str::from_utf8(&self.0).unwrap_or("???")
    }
}

impl fmt::Display for Currency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for Currency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Currency({})", self.as_str())
    }
}

/// The lowest balance the clearing wallet may reach: zero or negative.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Floor(i64);

impl Floor {
    pub const ZERO: Floor = Floor(0);
    /// No configured floor: only the range of the ledger bounds it.
    pub const NONE: Floor = Floor(-i64::MAX);

    /// `"0"` or `"-<canonical positive decimal>"` within the signed 64-bit
    /// range, so configuration and arithmetic agree exactly.
    pub fn parse(text: &str) -> Result<Floor, InputError> {
        if text == "0" {
            return Ok(Floor::ZERO);
        }
        let digits = text.strip_prefix('-').ok_or(InputError::Floor)?;
        let n = fsx_types::num::parse_decimal("clearing floor", digits, i64::MAX as u64)
            .map_err(|_| InputError::Floor)?;
        if n == 0 {
            return Err(InputError::Floor);
        }
        // n <= i64::MAX, so the negation cannot overflow.
        Ok(Floor(-(n as i64)))
    }

    pub const fn get(self) -> i64 {
        self.0
    }
}

impl fmt::Display for Floor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if *self == Floor::NONE {
            return f.write_str("none");
        }
        write!(f, "{}", self.0)
    }
}

/// The one reviewed transfer reason. More need a reviewed policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TransferReason {
    Gift,
}

impl TransferReason {
    pub fn parse(text: &str) -> Result<TransferReason, InputError> {
        match text {
            "gift" => Ok(TransferReason::Gift),
            _ => Err(InputError::Reason),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            TransferReason::Gift => "gift",
        }
    }
}

/// Validated `money.transfer` input. The payer is never part of it: the
/// core derives it from the current actor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transfer {
    pub to: CharacterId,
    pub amount: Amount,
    pub reason: TransferReason,
    /// The account kind; `None` is the default kind.
    pub kind: Option<AccountKind>,
}

impl Transfer {
    /// The canonical tuple compared for receipt equality: command, schema
    /// version, then `toCharacterId, amount, reason`, and the kind when it is
    /// not the default (schema 1.1). IDs are tokens and amounts canonical
    /// decimals, so no escaping is needed. Normalize first: the default kind
    /// named explicitly is the default.
    pub fn intent(&self) -> String {
        match &self.kind {
            None => format!(
                "[\"money.transfer\",\"{TRANSFER_VERSION}\",\"{}\",\"{}\",\"{}\"]",
                self.to.as_str(),
                self.amount,
                self.reason.as_str()
            ),
            Some(kind) => format!(
                "[\"money.transfer\",\"{TRANSFER_KIND_VERSION}\",\"{}\",\"{}\",\"{}\",\"{kind}\"]",
                self.to.as_str(),
                self.amount,
                self.reason.as_str()
            ),
        }
    }

    /// The command schema version of [`Transfer::intent`].
    pub fn version(&self) -> &'static str {
        match self.kind {
            None => TRANSFER_VERSION,
            Some(_) => TRANSFER_KIND_VERSION,
        }
    }

    /// The same transfer with the default kind written as `None`, so an
    /// omitted kind and the default named explicitly are one intent.
    pub fn normalized(&self, default: AccountKind) -> Transfer {
        Transfer {
            kind: self.kind.filter(|k| *k != default),
            ..self.clone()
        }
    }

    /// A transfer to oneself is invalid input, never a business refusal.
    pub fn check_payer(&self, payer: &CharacterId) -> Result<(), InputError> {
        if *payer == self.to {
            return Err(InputError::SelfTransfer);
        }
        Ok(())
    }
}

/// A wallet as the executor read it inside the transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalletState {
    pub currency: Currency,
    pub balance: Balance,
}

/// The balanced change for one transfer: debit the payer, credit the
/// recipient, both by `amount`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferPlan {
    pub amount: Amount,
    pub currency: Currency,
    pub payer_before: Balance,
    pub payer_after: Balance,
    pub recipient_before: Balance,
    pub recipient_after: Balance,
}

/// Why an opening issuance cannot proceed. Operator refusals, not receipts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueError {
    /// The clearing wallet would fall below its configured floor.
    FloorReached,
    /// The recipient would exceed the stored balance limit.
    LimitExceeded,
    /// The stored clearing balance is positive or below its floor already.
    ClearingInvalid,
}

impl fmt::Display for IssueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            IssueError::FloorReached => {
                "the clearing wallet would fall below economy.clearing_floor"
            }
            IssueError::LimitExceeded => "the wallet would exceed the balance limit",
            IssueError::ClearingInvalid => "the stored clearing balance is out of range",
        })
    }
}

impl std::error::Error for IssueError {}

/// The balanced change for one opening: debit clearing, credit the wallet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IssuePlan {
    pub amount: Amount,
    pub clearing_before: i64,
    pub clearing_after: i64,
    pub recipient_before: Balance,
    pub recipient_after: Balance,
}

/// Decide an opening issuance of `amount` from the clearing wallet.
pub fn plan_issue(
    clearing: i64,
    floor: Floor,
    recipient: Balance,
    amount: Amount,
) -> Result<IssuePlan, IssueError> {
    if clearing > 0 || clearing < floor.get() {
        return Err(IssueError::ClearingInvalid);
    }
    let recipient_after = recipient
        .get()
        .checked_add(amount.get())
        .and_then(|b| Balance::new(b).ok())
        .ok_or(IssueError::LimitExceeded)?;
    // Amounts are at most 9e12, well inside i64.
    let debit = i64::try_from(amount.get()).map_err(|_| IssueError::LimitExceeded)?;
    let clearing_after = clearing
        .checked_sub(debit)
        .filter(|c| *c >= floor.get())
        .ok_or(IssueError::FloorReached)?;
    Ok(IssuePlan {
        amount,
        clearing_before: clearing,
        clearing_after,
        recipient_before: recipient,
        recipient_after,
    })
}
