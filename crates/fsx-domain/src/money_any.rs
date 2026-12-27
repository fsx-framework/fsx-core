// SPDX-License-Identifier: GPL-3.0-only
//! Resource-level pay and charges: `money.payAny` and
//! `money.chargeAny` name a character, online or not, or a group account
//! instead of an actor. The rules of `money.pay` and `money.charge` hold:
//! pay is issuance under the resource's budget, a charge goes down to the
//! kind's floor.

use crate::groups::GroupId;
use crate::money::{AccountKind, MoneyReason, opt};
use fsx_types::{Amount, CharacterId};

/// Command schema version of `money.payAny` and `money.chargeAny`.
pub const MONEY_ANY_VERSION: &str = "1.0";

/// Whose money: a character's account of a kind, or a group's account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MoneyHolder {
    Character(CharacterId),
    Group(GroupId),
}

impl MoneyHolder {
    /// `character` or `group`, as intents name it.
    pub const fn kind(&self) -> &'static str {
        match self {
            MoneyHolder::Character(_) => "character",
            MoneyHolder::Group(_) => "group",
        }
    }

    pub fn id(&self) -> &str {
        match self {
            MoneyHolder::Character(c) => c.as_str(),
            MoneyHolder::Group(g) => g.as_str(),
        }
    }

    /// The result field naming it: `characterId` or `groupId`.
    pub const fn field(&self) -> &'static str {
        match self {
            MoneyHolder::Character(_) => "characterId",
            MoneyHolder::Group(_) => "groupId",
        }
    }
}

/// `money.payAny`: issuance into `to` under the calling resource's budget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PayAny {
    pub to: MoneyHolder,
    /// `None`: the default kind.
    pub kind: Option<AccountKind>,
    pub amount: Amount,
    pub reason: MoneyReason,
}

impl PayAny {
    /// The canonical tuple with the kind resolved (no default
    /// ambiguity): naming the default kind equals omitting it.
    pub fn intent(&self, default: AccountKind) -> String {
        format!(
            "[\"money.payAny\",\"{MONEY_ANY_VERSION}\",\"{}\",\"{}\",\"{}\",\"{}\",\"{}\"]",
            self.to.kind(),
            self.to.id(),
            self.kind.unwrap_or(default),
            self.amount,
            self.reason.as_str()
        )
    }
}

/// `money.chargeAny`: a debit of `from`, credited to a group account or to
/// the sink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChargeAny {
    pub from: MoneyHolder,
    /// `None`: the default kind.
    pub kind: Option<AccountKind>,
    pub amount: Amount,
    pub reason: MoneyReason,
    pub to_group: Option<GroupId>,
}

impl ChargeAny {
    /// The canonical tuple with the kind resolved, as [`PayAny::intent`].
    pub fn intent(&self, default: AccountKind) -> String {
        format!(
            "[\"money.chargeAny\",\"{MONEY_ANY_VERSION}\",\"{}\",\"{}\",\"{}\",\"{}\",\"{}\",{}]",
            self.from.kind(),
            self.from.id(),
            self.kind.unwrap_or(default),
            self.amount,
            self.reason.as_str(),
            opt(self.to_group.as_ref().map(GroupId::as_str))
        )
    }
}
