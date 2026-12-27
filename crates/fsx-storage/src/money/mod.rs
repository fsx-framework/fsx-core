// SPDX-License-Identifier: GPL-3.0-only
//! Money beyond the one wallet in SQLite: account kinds, moves, budgeted pay
//! and charges, group accounts, invoices, history and payroll.
//!
//! Every durable call follows the ordered operation algorithm of
//! `identity.rs`: receipt lookup first, era and reserve checks, then the
//! business plan, one sequence per new terminal outcome, guarded balance
//! updates, balanced postings (`economy::post`), audit and a receipt,
//! committed once. A call that changes balances posts one ledger transaction
//! (code `transfer`) under its key; a payroll run posts one (code `payroll`)
//! per payment under the run's key.

use crate::StorageError;
use crate::cached::Cached;
use crate::economy::{Line, Settings, ledger_id, not_enabled, peek_sequence, post};
use crate::identity::{Entry, Row, SqliteStorage, expect_one, find, outside_era, receipt, record};
use crate::tx::Transaction;
use fsx_core::money::{MoneyCall, MoneyOutcome};
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::{Actor, Scope};
use fsx_domain::economy::Currency;
use fsx_domain::groups::{Grade, GroupId};
use fsx_domain::money::{AccountKind, GroupAccount, Kinds, PayrollSettings};
use fsx_types::{CharacterId, EraId, ErrorCode, ReceiptReason};
use rusqlite::params;
use std::collections::BTreeMap;

pub(crate) mod any;
pub(crate) mod budget;
pub(crate) mod changes;
pub(crate) mod history;
pub(crate) mod invoices;
pub(crate) mod joint;
pub(crate) mod ops;
pub(crate) mod pause;
pub(crate) mod payroll;
pub mod reconcile;
pub mod sync;
pub(crate) mod wallets;

/// The kind of a world without `[economy.accounts]`, and the contract's
/// default for `[economy] default_account`.
pub const DEFAULT_KIND: &str = "bank";

/// Account kinds, group accounts and payroll, from the configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Money {
    pub kinds: Kinds,
    /// Configured groups with an account or a salary.
    pub groups: BTreeMap<GroupId, GroupMoney>,
    pub payroll: Option<PayrollSettings>,
    /// `[economy.accounts]` is configured: the `accounts` field is
    /// projected. Without it the one implicit kind is only `balance`, so
    /// existing views and traces are unchanged.
    pub explicit_kinds: bool,
}

/// One group's money settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GroupMoney {
    /// `account = true`, with who may view, withdraw and invoice.
    pub account: Option<GroupAccount>,
    /// Salary in minor units by grade; a grade past the end earns nothing.
    pub salaries: Vec<u64>,
    /// `off_duty_pay` by grade: paid off duty instead of the payroll's ratio.
    /// A grade past the end or `None` uses the ratio.
    pub off_duty: Vec<Option<u64>>,
}

impl Money {
    /// The default kind `bank` alone, no group accounts, no payroll.
    pub fn implicit() -> Money {
        let bank = AccountKind::parse(DEFAULT_KIND).expect("a valid kind");
        Money {
            kinds: Kinds::implicit(bank),
            groups: BTreeMap::new(),
            payroll: None,
            explicit_kinds: false,
        }
    }

    /// The group's account, if it has one.
    pub fn account(&self, group: &GroupId) -> Option<GroupAccount> {
        self.groups.get(group).and_then(|g| g.account)
    }

    /// The salary of `grade` in `group`.
    pub fn salary(&self, group: &GroupId, grade: Grade) -> u64 {
        self.groups
            .get(group)
            .and_then(|g| g.salaries.get(usize::from(grade.get())))
            .copied()
            .unwrap_or(0)
    }

    /// The `off_duty_pay` of `grade` in `group`, if it sets one.
    pub fn off_duty_pay(&self, group: &GroupId, grade: Grade) -> Option<u64> {
        self.groups
            .get(group)
            .and_then(|g| g.off_duty.get(usize::from(grade.get())))
            .copied()
            .flatten()
    }
}

/// Insert a keyed ledger transaction (code `transfer`, or `payroll` with
/// `payroll` true via [`insert_payroll_ledger`]).
pub(crate) fn insert_ledger(
    tx: &Transaction<'_>,
    ledger: &str,
    sequence: i64,
    key_id: Option<i64>,
    reason: &str,
    currency: Currency,
    now: i64,
) -> Result<(), Fault> {
    insert_coded(
        tx, ledger, sequence, key_id, "transfer", reason, currency, now,
    )
}

/// A payroll payment's ledger transaction under the run's key.
pub(crate) fn insert_payroll_ledger(
    tx: &Transaction<'_>,
    ledger: &str,
    sequence: i64,
    key_id: i64,
    currency: Currency,
    now: i64,
) -> Result<(), Fault> {
    insert_coded(
        tx,
        ledger,
        sequence,
        Some(key_id),
        "payroll",
        fsx_domain::money::PAYROLL_REASON,
        currency,
        now,
    )
}

#[allow(clippy::too_many_arguments)]
fn insert_coded(
    tx: &Transaction<'_>,
    ledger: &str,
    sequence: i64,
    key_id: Option<i64>,
    code: &str,
    reason: &str,
    currency: Currency,
    now: i64,
) -> Result<(), Fault> {
    expect_one(tx.execute_cached(
        "INSERT INTO ledger_transactions \
         (ledger_id, sequence, key_id, grant_key, code, reason, currency, created_at) \
         VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?7)",
        params![
            ledger,
            sequence,
            key_id,
            code,
            reason,
            currency.as_str(),
            now
        ],
    ))
}

/// A durable call's command, schema, normalized intent and audit subject.
pub(crate) struct Head<'a> {
    pub(crate) command: &'a str,
    pub(crate) version: &'a str,
    pub(crate) intent: &'a str,
    pub(crate) subject: &'a str,
}

impl Head<'_> {
    fn entry<'b>(
        &'b self,
        status: Status,
        reason: Option<ReceiptReason>,
        result: Option<&'b str>,
    ) -> Entry<'b> {
        Entry {
            command: self.command,
            version: self.version,
            intent: Some(self.intent),
            status,
            reason,
            result,
            subject: Some(self.subject),
        }
    }
}

/// A new durable call's open transaction, or its answer without one.
pub(crate) enum Begun<'s> {
    Answered(Answer),
    Fresh { tx: Transaction<'s> },
}

/// The opening steps: the stored outcome under the scoped key (a cancelled
/// key stays cancelled, the same tuple returns the stored receipt, another is
/// `ID_CONFLICT`), then the open era and the reserve.
pub(crate) fn begin<'s>(
    s: &'s mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    intent: &str,
) -> Result<Begun<'s>, Fault> {
    let low = s.low_space();
    let tx = match s.begin()? {
        Ok(tx) => tx,
        Err(r) => return Ok(Begun::Answered(Err(r))),
    };
    if let Some(row) = find(&tx, scope)? {
        let answer = if row.status == "cancelled" || row.intent.as_deref() == Some(intent) {
            Ok(receipt(&scope.operation, &row)?)
        } else {
            Err(Refusal::new(
                ErrorCode::IdConflict,
                "operation ID reused with different input",
            ))
        };
        return Ok(Begun::Answered(answer));
    }
    if scope.operation.era() != *era {
        return Ok(Begun::Answered(Err(outside_era())));
    }
    if let Some(r) = low {
        return Ok(Begun::Answered(Err(r)));
    }
    Ok(Begun::Fresh { tx })
}

/// Record a declined receipt.
pub(crate) fn decline(
    tx: &Transaction<'_>,
    scope: &Scope,
    era: &EraId,
    head: &Head<'_>,
    reason: ReceiptReason,
    now: i64,
) -> Result<Row, Fault> {
    record(
        tx,
        scope,
        era,
        &head.entry(Status::Declined, Some(reason), None),
        now,
    )
}

/// Record a committed receipt whose result names a new ledger
/// transaction, then the transaction (code `transfer`, `reason`) and its
/// balanced postings. Returns the receipt row and the ledger ID.
#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_posted(
    tx: &Transaction<'_>,
    scope: &Scope,
    era: &EraId,
    head: &Head<'_>,
    result: impl FnOnce(&str) -> serde_json::Value,
    reason: &str,
    currency: Currency,
    lines: &[Line],
    now: i64,
) -> Result<(Row, String), Fault> {
    let sequence = peek_sequence(tx)?;
    let ledger = ledger_id(sequence);
    let result = result(&ledger).to_string();
    let row = record(
        tx,
        scope,
        era,
        &head.entry(Status::Committed, None, Some(&result)),
        now,
    )?;
    if row.sequence != sequence {
        return Err(Fault::Integrity(
            "sequence moved inside a transaction".into(),
        ));
    }
    insert_ledger(
        tx,
        &ledger,
        sequence,
        Some(row.key_id),
        reason,
        currency,
        now,
    )?;
    post(tx, &ledger, lines)?;
    Ok((row, ledger))
}

/// Record a committed receipt without postings, `result` built from the
/// sequence it takes.
pub(crate) fn commit_plain(
    tx: &Transaction<'_>,
    scope: &Scope,
    era: &EraId,
    head: &Head<'_>,
    result: impl FnOnce(i64) -> serde_json::Value,
    now: i64,
) -> Result<Row, Fault> {
    let sequence = peek_sequence(tx)?;
    let result = result(sequence).to_string();
    let row = record(
        tx,
        scope,
        era,
        &head.entry(Status::Committed, None, Some(&result)),
        now,
    )?;
    if row.sequence != sequence {
        return Err(Fault::Integrity(
            "sequence moved inside a transaction".into(),
        ));
    }
    Ok(row)
}

/// The ready character of a gameplay scope.
pub(crate) fn actor(scope: &Scope) -> Result<&CharacterId, Fault> {
    match &scope.actor {
        Actor::Character(c) => Ok(c),
        Actor::Account(_) | Actor::Resource(_) => Err(Fault::Integrity(
            "a money call without a ready character".into(),
        )),
    }
}

pub(crate) fn invalid(message: &'static str) -> Refusal {
    Refusal::new(ErrorCode::InvalidArgument, message)
}

/// The economy settings, or the refusal of a storage without them.
pub(crate) fn settings(s: &SqliteStorage) -> Result<Settings, Refusal> {
    s.economy().ok_or_else(not_enabled)
}

/// Dispatch one durable money call.
pub(crate) fn call(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    call: &MoneyCall,
    now: i64,
) -> Result<MoneyOutcome, Fault> {
    match call {
        MoneyCall::Move(input) => ops::money_move(s, scope, era, input, now),
        MoneyCall::Pay(input, Some(budget)) => ops::pay(s, scope, era, input, budget, now),
        MoneyCall::PayAny(input, Some(budget)) => any::pay(s, scope, era, input, budget, now),
        MoneyCall::ChargeAny(input) => any::charge(s, scope, era, input, now),
        MoneyCall::Pay(_, None) | MoneyCall::PayAny(_, None) => Ok(MoneyOutcome::only(Err(
            Refusal::new(ErrorCode::Forbidden, "the resource has no money budget"),
        ))),
        MoneyCall::Charge(input) => ops::charge(s, scope, era, input, now),
        MoneyCall::GroupMove(input) => ops::group_move(s, scope, era, input, now),
        MoneyCall::CreateInvoice(input) => invoices::create(s, scope, era, input, now),
        MoneyCall::CloseInvoice(input) => invoices::close(s, scope, era, input, now),
        MoneyCall::CreateJoint(input) => {
            let joint = s.joint;
            joint::create(s, scope, era, input, joint, now)
        }
        MoneyCall::ChangeMember(input) => {
            let joint = s.joint;
            joint::change_member(s, scope, era, input, joint, now)
        }
        MoneyCall::JointMove(input) => joint::joint_move(s, scope, era, input, now),
        MoneyCall::JointTransfer(input) => joint::transfer(s, scope, era, input, now),
        MoneyCall::CreateAny(input) => invoices::create_any(s, scope, era, input, now),
        MoneyCall::CancelAny(input) => invoices::cancel_any(s, scope, era, input, now),
    }
}

/// A positive amount as stored (well inside i64).
pub(crate) fn stored_amount(amount: fsx_types::Amount) -> Result<i64, Fault> {
    i64::try_from(amount.get()).map_err(|_| Fault::Integrity("an amount exceeds i64".into()))
}

/// A failed read of the money tables, for offline tools.
pub(crate) fn failed(context: &str) -> impl Fn(rusqlite::Error) -> StorageError + '_ {
    move |e| StorageError::failed(context, e)
}
