// SPDX-License-Identifier: GPL-3.0-only
//! Money beyond the one wallet on the executor: the durable money calls, the
//! reads, payroll and the `money` events.
//!
//! A durable money call is one storage transaction answered like any
//! durable command. Storage also names the characters whose views it
//! changed (the actor first) and the events it raised, so the executor can
//! publish both after a new commit, ahead of the result. A stored receipt
//! changes nothing and raises nothing.

use crate::outcome::Answer;
use fsx_domain::economy::Currency;
use fsx_domain::groups::{Grade, GroupId};
use fsx_domain::joint::{
    ChangeMember, CreateJoint, JointAccountId, JointMove, JointRole, JointTransfer,
};
use fsx_domain::money::{
    AccountKind, Budget, CancelResourceInvoice, ChargeMoney, CloseInvoice, Counterparty,
    CreateInvoice, CreateResourceInvoice, GroupMove, InvoiceFrom, InvoiceId, InvoiceStatus,
    MoveMoney, PayMoney,
};
use fsx_domain::money_any::{ChargeAny, MoneyHolder, PayAny};
use fsx_types::CharacterId;
use serde_json::{Value, json};

/// Entries per `money.history` page and invoices per `invoice.list` page.
pub const PAGE: u32 = 16;

/// One durable money call, validated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MoneyCall {
    Move(MoveMoney),
    /// `money.pay` under the calling resource's budget, which the server
    /// supplies from its configuration; `None` until it does.
    Pay(PayMoney, Option<Budget>),
    Charge(ChargeMoney),
    GroupMove(GroupMove),
    CreateInvoice(CreateInvoice),
    CloseInvoice(CloseInvoice),
    /// Joint accounts.
    CreateJoint(CreateJoint),
    ChangeMember(ChangeMember),
    JointMove(JointMove),
    JointTransfer(JointTransfer),
    /// Resource-level: `invoice.createAny` and `invoice.cancelAny`, in the
    /// calling resource's own scope.
    CreateAny(CreateResourceInvoice),
    CancelAny(CancelResourceInvoice),
    /// Resource-level: `money.payAny` under the calling
    /// resource's budget, as [`MoneyCall::Pay`], and `money.chargeAny`.
    PayAny(PayAny, Option<Budget>),
    ChargeAny(ChargeAny),
}

/// `money.balanceAny`: a holder's balance in every configured kind, by
/// kind; a group's in the default kind alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HolderBalances {
    pub holder: MoneyHolder,
    pub balances: Vec<(AccountKind, i64)>,
    pub default: AccountKind,
    pub currency: Currency,
}

impl HolderBalances {
    /// `characterId` or `groupId`, `accounts` as the projected field,
    /// `defaultAccount` and `currency`.
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "accounts": crate::projection::accounts(&self.balances),
            "defaultAccount": self.default.as_str(),
            "currency": self.currency.as_str(),
        });
        v[self.holder.field()] = self.holder.id().into();
        v
    }
}

/// What storage answers for a durable money call: the receipt or refusal,
/// and for a new commit the characters whose views changed and the events
/// it raised.
#[derive(Clone, Debug, PartialEq)]
pub struct MoneyOutcome {
    pub answer: Answer,
    pub affected: Vec<CharacterId>,
    pub events: Vec<MoneyEvent>,
}

impl MoneyOutcome {
    /// An answer that changed nothing: a refusal or a stored receipt.
    pub fn only(answer: Answer) -> MoneyOutcome {
        MoneyOutcome {
            answer,
            affected: Vec::new(),
            events: Vec::new(),
        }
    }
}

/// A `money` event, delivered to resources holding `money.read`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MoneyEvent {
    /// One payroll payment (`money.payroll`).
    Payroll {
        character: CharacterId,
        group: GroupId,
        grade: Grade,
        amount: u64,
        on_duty: bool,
        interval_start: i64,
        ledger: String,
    },
    /// An invoice was created, paid or cancelled (`invoice.changed`).
    /// `label` is a resource invoice's `fromLabel`.
    Invoice {
        invoice: InvoiceId,
        status: InvoiceStatus,
        from: InvoiceFrom,
        label: Option<String>,
        to: CharacterId,
        group: Option<GroupId>,
    },
    /// One holder's balance changed in a committed ledger transaction
    /// (`money.changed`).
    Changed(MoneyChange),
}

/// Whose wallet a `money.changed` names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Holder {
    Character(CharacterId),
    Group(GroupId),
    Account(JointAccountId),
}

/// One posting to a character, group or joint account wallet, after
/// commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoneyChange {
    pub ledger: String,
    /// The ledger transaction's durable sequence: the publishing order.
    pub sequence: u64,
    pub holder: Holder,
    pub kind: AccountKind,
    /// Signed minor units.
    pub delta: i64,
    /// The wallet's balance right after this posting.
    pub balance: i64,
    pub reason: String,
    pub counterparty: Counterparty,
    /// The character whose operation it was, if any.
    pub actor: Option<CharacterId>,
}

impl MoneyChange {
    fn to_json(&self) -> Value {
        let mut v = json!({
            "event": "money.changed",
            "ledgerId": self.ledger,
            "kind": self.kind.as_str(),
            "delta": self.delta.to_string(),
            "balance": self.balance.to_string(),
            "reason": self.reason,
            "counterpartyKind": self.counterparty.as_str(),
        });
        let (key, id) = match &self.holder {
            Holder::Character(c) => ("characterId", c.as_str()),
            Holder::Group(g) => ("groupId", g.as_str()),
            Holder::Account(a) => ("accountId", a.as_str()),
        };
        v[key] = id.into();
        if let Some(a) = &self.actor {
            v["actorId"] = a.as_str().into();
        }
        v
    }
}

impl MoneyEvent {
    /// The wire form inside a `money` frame.
    pub fn to_json(&self) -> Value {
        match self {
            MoneyEvent::Payroll {
                character,
                group,
                grade,
                amount,
                on_duty,
                interval_start,
                ledger,
            } => json!({
                "event": "money.payroll",
                "characterId": character.as_str(),
                "groupId": group.as_str(),
                "grade": grade.get(),
                "amount": amount.to_string(),
                "onDuty": on_duty,
                "intervalStart": interval_start.to_string(),
                "ledgerId": ledger,
            }),
            MoneyEvent::Invoice {
                invoice,
                status,
                from,
                label,
                to,
                group,
            } => {
                let mut v = json!({
                    "event": "invoice.changed",
                    "invoiceId": invoice.as_str(),
                    "status": status.as_str(),
                    "toCharacterId": to.as_str(),
                });
                put_from(&mut v, from, label.as_deref());
                if let Some(g) = group {
                    v["fromGroup"] = g.as_str().into();
                }
                v
            }
            MoneyEvent::Changed(c) => c.to_json(),
        }
    }
}

/// A joint account as `accounts.list` and `accounts.get` show it, with the
/// actor's role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JointView {
    pub account: JointAccountId,
    pub number: Option<String>,
    pub label: String,
    pub owner: CharacterId,
    pub role: JointRole,
    pub balance: i64,
    pub currency: Currency,
    /// Every member and role, for `accounts.get`; empty in a list.
    pub members: Vec<(CharacterId, JointRole)>,
}

impl JointView {
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "accountId": self.account.as_str(),
            "label": self.label,
            "ownerId": self.owner.as_str(),
            "role": self.role.as_str(),
            "balance": self.balance.to_string(),
            "currency": self.currency.as_str(),
        });
        if let Some(n) = &self.number {
            v["number"] = n.as_str().into();
        }
        if !self.members.is_empty() {
            v["members"] = self
                .members
                .iter()
                .map(|(c, r)| json!({"characterId": c.as_str(), "role": r.as_str()}))
                .collect();
        }
        v
    }
}

/// `fromCharacterId`, or `fromResource` and `fromLabel`.
fn put_from(v: &mut Value, from: &InvoiceFrom, label: Option<&str>) {
    match from {
        InvoiceFrom::Character(c) => v["fromCharacterId"] = c.as_str().into(),
        InvoiceFrom::Resource(r) => {
            v["fromResource"] = r.as_str().into();
            v["fromLabel"] = label.unwrap_or_default().into();
        }
    }
}

/// One ledger entry of the actor as `money.history` shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub ledger: String,
    /// The transaction's durable sequence and the entry's line: the order
    /// and the cursor key.
    pub sequence: u64,
    pub line: u32,
    pub kind: AccountKind,
    /// Signed: a debit is negative.
    pub amount: i64,
    pub counterparty: Counterparty,
    pub reason: String,
    /// Unix milliseconds.
    pub at_ms: i64,
}

impl HistoryEntry {
    pub fn to_json(&self) -> Value {
        json!({
            "ledgerId": self.ledger,
            "kind": self.kind.as_str(),
            "amount": self.amount.to_string(),
            "counterpartyKind": self.counterparty.as_str(),
            "reason": self.reason,
            "at": self.at_ms.to_string(),
        })
    }
}

/// Which invoices `invoice.list` pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvoiceRole {
    Received,
    Sent,
}

impl InvoiceRole {
    pub fn parse(text: &str) -> Option<InvoiceRole> {
        match text {
            "received" => Some(InvoiceRole::Received),
            "sent" => Some(InvoiceRole::Sent),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            InvoiceRole::Received => "received",
            InvoiceRole::Sent => "sent",
        }
    }
}

/// One invoice as `invoice.list` shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvoiceView {
    pub invoice: InvoiceId,
    pub sequence: u64,
    pub from: InvoiceFrom,
    /// A resource invoice's `fromLabel`.
    pub label: Option<String>,
    pub group: Option<GroupId>,
    pub to: CharacterId,
    pub amount: u64,
    pub currency: Currency,
    pub reason: String,
    pub status: InvoiceStatus,
    /// Unix milliseconds.
    pub created_ms: i64,
    pub closed_ms: Option<i64>,
}

impl InvoiceView {
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "invoiceId": self.invoice.as_str(),
            "toCharacterId": self.to.as_str(),
            "amount": self.amount.to_string(),
            "currency": self.currency.as_str(),
            "reason": self.reason,
            "status": self.status.as_str(),
            "createdAt": self.created_ms.to_string(),
        });
        put_from(&mut v, &self.from, self.label.as_deref());
        if let Some(g) = &self.group {
            v["fromGroup"] = g.as_str().into();
        }
        if let Some(c) = self.closed_ms {
            v["closedAt"] = c.to_string().into();
        }
        v
    }
}

/// A selected character payroll considers, with its session duty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PayrollCandidate {
    pub character: CharacterId,
    pub on_duty: bool,
}

/// What one payroll attempt did. `ran` is false when the interval had
/// already run or nobody selected was owed anything.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PayrollOutcome {
    pub ran: bool,
    pub paid: Vec<CharacterId>,
    pub events: Vec<MoneyEvent>,
}

/// One page cursor: `v1-<sequence>[-<line>]-<binding>`, bound to its owner
/// and query like `operation.recent`'s.
pub(crate) fn cursor(sequence: u64, line: Option<u32>, binding: &str) -> String {
    match line {
        Some(l) => format!("v1-{sequence}-{l}-{binding}"),
        None => format!("v1-{sequence}-{binding}"),
    }
}

/// The `(sequence, line)` of a cursor for `binding`, or `None` when it does
/// not belong to this query. `lined` says whether it carries a line.
pub(crate) fn parse_cursor(text: &str, binding: &str, lined: bool) -> Option<(u64, u32)> {
    let rest = text.strip_prefix("v1-")?;
    let mut parts = rest.split('-');
    let number = |s: &str, max: usize| {
        (!s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u64>().ok())
            .flatten()
    };
    let sequence = number(parts.next()?, 19).filter(|n| *n > 0)?;
    let line = if lined {
        u32::try_from(number(parts.next()?, 2)?).ok()?
    } else {
        0
    };
    if parts.next()? != binding || parts.next().is_some() {
        return None;
    }
    Some((sequence, line))
}
