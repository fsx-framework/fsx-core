// SPDX-License-Identifier: GPL-3.0-only
//! `money.move`, `money.pay`, `money.charge` and `money.groupMove`, and the
//! `accounts` and `money.groupBalance` reads.
//!
//! Each durable call plans against the wallets read inside its
//! transaction and records the first business refusal in this order: the
//! character concerned is unknown (`RECIPIENT_UNAVAILABLE`), the group
//! policy (`POLICY_DENIED`), the budget or the issuance floor
//! (`BUDGET_EXCEEDED`), funds down to the kind's floor
//! (`INSUFFICIENT_FUNDS`), the destination's limit (`LIMIT_EXCEEDED`).

use super::wallets::{self, Held, Owner};
use super::{Begun, Head, actor, begin, commit_posted, decline, invalid, settings};
use crate::cached::Cached;
use crate::economy::{Line, Settings};
use crate::identity::{SqliteStorage, commit, expect_one, integrity, receipt};
use crate::tx::Transaction;
use fsx_core::money::MoneyOutcome;
use fsx_core::outcome::{Fault, Refusal};
use fsx_core::storage::Scope;
use fsx_domain::economy::Currency;
use fsx_domain::groups::GroupId;
use fsx_domain::money::{
    AccountKind, BUDGET_WINDOW_SECS, Budget, CHARGE_VERSION, ChargeMoney, Direction,
    GROUP_MOVE_VERSION, GroupMove, MOVE_VERSION, MoveMoney, PAY_VERSION, PayMoney, Step,
    WALLET_MAX, credit, debit, plan_pair,
};
use fsx_types::{CharacterId, EraId, ErrorCode, ReceiptReason};
use rusqlite::{Connection, params};
use serde_json::json;

/// The configured floor of `kind`, or the refusal of an unknown kind.
fn floor_of(settings: &Settings, kind: &AccountKind) -> Result<i64, Refusal> {
    settings
        .money
        .kinds
        .get(kind)
        .map(|d| d.floor)
        .ok_or_else(|| invalid("kind is not a configured account kind"))
}

/// One posting of a planned step on a wallet that may open now.
fn line(
    tx: &Transaction<'_>,
    owner: Owner<'_>,
    currency: Currency,
    held: &Held,
    step: Step,
    now: i64,
) -> Result<Line, Fault> {
    Ok(Line {
        wallet: wallets::ensure(tx, owner, currency, held, now)?,
        before: step.before,
        after: step.after,
    })
}

/// Unwrap a [`Begun`], returning its answer from the caller.
macro_rules! fresh {
    ($begun:expr) => {
        match $begun {
            Begun::Answered(a) => return Ok(MoneyOutcome::only(a)),
            Begun::Fresh { tx } => tx,
        }
    };
}

/// A refusal before execution as an outcome.
fn refused(r: Refusal) -> Result<MoneyOutcome, Fault> {
    Ok(MoneyOutcome::only(Err(r)))
}

/// `money.move`: between two kinds of the actor.
pub(crate) fn money_move(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &MoveMoney,
    now: i64,
) -> Result<MoneyOutcome, Fault> {
    let settings = match settings(s) {
        Ok(v) => v,
        Err(r) => return refused(r),
    };
    let (from_floor, to_max) = match (
        floor_of(&settings, &input.from),
        floor_of(&settings, &input.to),
    ) {
        (Ok(f), Ok(_)) => (f, WALLET_MAX),
        (Err(r), _) | (_, Err(r)) => return refused(r),
    };
    let me = actor(scope)?.clone();
    let intent = input.intent();
    let tx = fresh!(begin(s, scope, era, &intent)?);
    let head = Head {
        command: "money.move",
        version: MOVE_VERSION,
        intent: &intent,
        subject: me.as_str(),
    };
    let currency = settings.currency;
    let from_owner = Owner::Character(&me, input.from);
    let to_owner = Owner::Character(&me, input.to);
    let from = wallets::held(&tx, from_owner, currency)?;
    let to = wallets::held(&tx, to_owner, currency)?;
    let (row, affected) =
        match plan_pair(from.balance, from_floor, to.balance, to_max, input.amount) {
            Err(reason) => (decline(&tx, scope, era, &head, reason, now)?, Vec::new()),
            Ok((a, b)) => {
                let lines = [
                    line(&tx, from_owner, currency, &from, a, now)?,
                    line(&tx, to_owner, currency, &to, b, now)?,
                ];
                let result = |ledger: &str| {
                    json!({
                        "from": input.from.as_str(),
                        "to": input.to.as_str(),
                        "amount": input.amount.to_string(),
                        "currency": currency.as_str(),
                        "ledgerId": ledger,
                    })
                };
                let (row, _) = commit_posted(
                    &tx, scope, era, &head, result, "move", currency, &lines, now,
                )?;
                (row, vec![me.clone()])
            }
        };
    commit(tx)?;
    Ok(MoneyOutcome {
        answer: Ok(receipt(&scope.operation, &row)?),
        affected,
        events: Vec::new(),
    })
}

/// What `resource` paid within the budget window ending at `now`.
fn spent(conn: &Connection, resource: &str, now: i64) -> Result<u64, Fault> {
    let total: i64 = conn
        .query_row_cached(
            "SELECT coalesce(sum(amount), 0) FROM money_payments \
             WHERE resource = ?1 AND paid_at > ?2",
            params![resource, now - BUDGET_WINDOW_SECS],
            |r| r.get(0),
        )
        .map_err(integrity)?;
    u64::try_from(total).map_err(|_| Fault::Integrity("stored payments are negative".into()))
}

/// `money.pay`: issuance into a character's kind under the caller's budget.
pub(crate) fn pay(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &PayMoney,
    budget: &Budget,
    now: i64,
) -> Result<MoneyOutcome, Fault> {
    let settings = match settings(s) {
        Ok(v) => v,
        Err(r) => return refused(r),
    };
    if let Err(r) = floor_of(&settings, &input.kind) {
        return refused(r);
    }
    let me = actor(scope)?.clone();
    let target = input.target(&me).clone();
    let intent = input.intent(&me);
    let tx = fresh!(begin(s, scope, era, &intent)?);
    let head = Head {
        command: "money.pay",
        version: PAY_VERSION,
        intent: &intent,
        subject: target.as_str(),
    };
    let currency = settings.currency;
    let owner = Owner::Character(&target, input.kind);
    let clearing = wallets::held(&tx, Owner::Clearing, currency)?;
    let wallet = wallets::held(&tx, owner, currency)?;
    let planned = if !wallets::member(&tx, &target, currency, settings.default_kind())? {
        Err(ReceiptReason::RecipientUnavailable)
    } else {
        budget
            .allows(spent(&tx, scope.resource.as_str(), now)?, input.amount)
            .and_then(|()| {
                debit(clearing.balance, input.amount, settings.floor.get())
                    .map_err(|_| ReceiptReason::BudgetExceeded)
            })
            .and_then(|c| {
                credit(wallet.balance, input.amount, WALLET_MAX).map(|w| {
                    (
                        Step {
                            before: clearing.balance,
                            after: c,
                        },
                        Step {
                            before: wallet.balance,
                            after: w,
                        },
                    )
                })
            })
    };
    let (row, affected) = match planned {
        Err(reason) => (decline(&tx, scope, era, &head, reason, now)?, Vec::new()),
        Ok((c, w)) => {
            let lines = [
                line(&tx, Owner::Clearing, currency, &clearing, c, now)?,
                line(&tx, owner, currency, &wallet, w, now)?,
            ];
            let result = |ledger: &str| {
                json!({
                    "characterId": target.as_str(),
                    "kind": input.kind.as_str(),
                    "amount": input.amount.to_string(),
                    "currency": currency.as_str(),
                    "ledgerId": ledger,
                })
            };
            let (row, ledger) = commit_posted(
                &tx,
                scope,
                era,
                &head,
                result,
                input.reason.as_str(),
                currency,
                &lines,
                now,
            )?;
            expect_one(tx.execute_cached(
                "INSERT INTO money_payments \
                 (ledger_id, key_id, resource, character_id, kind, amount, paid_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    ledger,
                    row.key_id,
                    scope.resource.as_str(),
                    target.as_str(),
                    input.kind.as_str(),
                    i64::try_from(input.amount.get()).map_err(|_| Fault::Integrity(
                        "an amount exceeds i64".into()
                    ))?,
                    now
                ],
            ))?;
            (row, vec![me.clone(), target.clone()])
        }
    };
    commit(tx)?;
    Ok(MoneyOutcome {
        answer: Ok(receipt(&scope.operation, &row)?),
        affected,
        events: Vec::new(),
    })
}

/// `money.charge`: a debit credited to a group account or to the sink.
pub(crate) fn charge(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &ChargeMoney,
    now: i64,
) -> Result<MoneyOutcome, Fault> {
    let settings = match settings(s) {
        Ok(v) => v,
        Err(r) => return refused(r),
    };
    let floor = match floor_of(&settings, &input.kind) {
        Ok(f) => f,
        Err(r) => return refused(r),
    };
    if let Some(g) = &input.to_group
        && settings.money.account(g).is_none()
    {
        return refused(invalid("toGroup is not a group with an account"));
    }
    let me = actor(scope)?.clone();
    let target = input.target(&me).clone();
    let intent = input.intent(&me);
    let tx = fresh!(begin(s, scope, era, &intent)?);
    let head = Head {
        command: "money.charge",
        version: CHARGE_VERSION,
        intent: &intent,
        subject: target.as_str(),
    };
    let currency = settings.currency;
    let default = settings.default_kind();
    let from_owner = Owner::Character(&target, input.kind);
    let (to_owner, to_max) = match &input.to_group {
        Some(g) => (Owner::Group(g, default), WALLET_MAX),
        None => (Owner::Sink, i64::MAX),
    };
    let from = wallets::held(&tx, from_owner, currency)?;
    let to = wallets::held(&tx, to_owner, currency)?;
    let planned = if wallets::member(&tx, &target, currency, default)? {
        plan_pair(from.balance, floor, to.balance, to_max, input.amount)
    } else {
        Err(ReceiptReason::RecipientUnavailable)
    };
    let (row, affected) = match planned {
        Err(reason) => (decline(&tx, scope, era, &head, reason, now)?, Vec::new()),
        Ok((a, b)) => {
            let lines = [
                line(&tx, from_owner, currency, &from, a, now)?,
                line(&tx, to_owner, currency, &to, b, now)?,
            ];
            let result = |ledger: &str| {
                let mut v = json!({
                    "characterId": target.as_str(),
                    "kind": input.kind.as_str(),
                    "amount": input.amount.to_string(),
                    "currency": currency.as_str(),
                    "ledgerId": ledger,
                });
                if let Some(g) = &input.to_group {
                    v["toGroup"] = g.as_str().into();
                }
                v
            };
            let (row, _) = commit_posted(
                &tx,
                scope,
                era,
                &head,
                result,
                input.reason.as_str(),
                currency,
                &lines,
                now,
            )?;
            (row, vec![me.clone(), target.clone()])
        }
    };
    commit(tx)?;
    Ok(MoneyOutcome {
        answer: Ok(receipt(&scope.operation, &row)?),
        affected,
        events: Vec::new(),
    })
}

/// `money.groupMove`: between the actor's default kind and a group account.
pub(crate) fn group_move(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &GroupMove,
    now: i64,
) -> Result<MoneyOutcome, Fault> {
    let settings = match settings(s) {
        Ok(v) => v,
        Err(r) => return refused(r),
    };
    let Some(account) = settings.money.account(&input.group) else {
        return refused(invalid("groupId is not a group with an account"));
    };
    let me = actor(scope)?.clone();
    let intent = input.intent();
    let tx = fresh!(begin(s, scope, era, &intent)?);
    let head = Head {
        command: "money.groupMove",
        version: GROUP_MOVE_VERSION,
        intent: &intent,
        subject: input.group.as_str(),
    };
    let currency = settings.currency;
    let default = settings.default_kind();
    let mine = Owner::Character(&me, default);
    let theirs = Owner::Group(&input.group, default);
    let (from_owner, to_owner) = match input.direction {
        Direction::Deposit => (mine, theirs),
        Direction::Withdraw => (theirs, mine),
    };
    let grade = wallets::grade_of(&tx, &me, &input.group)?;
    let allowed = match input.direction {
        Direction::Deposit => account.deposits(grade),
        Direction::Withdraw => account.manages(grade),
    };
    let from = wallets::held(&tx, from_owner, currency)?;
    let to = wallets::held(&tx, to_owner, currency)?;
    let planned = if allowed {
        plan_pair(from.balance, 0, to.balance, WALLET_MAX, input.amount)
    } else {
        Err(ReceiptReason::PolicyDenied)
    };
    let (row, affected) = match planned {
        Err(reason) => (decline(&tx, scope, era, &head, reason, now)?, Vec::new()),
        Ok((a, b)) => {
            let lines = [
                line(&tx, from_owner, currency, &from, a, now)?,
                line(&tx, to_owner, currency, &to, b, now)?,
            ];
            let result = |ledger: &str| {
                json!({
                    "groupId": input.group.as_str(),
                    "direction": input.direction.as_str(),
                    "amount": input.amount.to_string(),
                    "currency": currency.as_str(),
                    "ledgerId": ledger,
                })
            };
            let (row, _) = commit_posted(
                &tx,
                scope,
                era,
                &head,
                result,
                input.ledger_reason(),
                currency,
                &lines,
                now,
            )?;
            (row, vec![me.clone()])
        }
    };
    commit(tx)?;
    Ok(MoneyOutcome {
        answer: Ok(receipt(&scope.operation, &row)?),
        affected,
        events: Vec::new(),
    })
}

/// The `accounts` field: every configured kind's balance, by kind.
pub(crate) fn accounts(
    s: &SqliteStorage,
    character: &CharacterId,
) -> Result<Result<Vec<(AccountKind, i64)>, Refusal>, Fault> {
    let settings = match settings(s) {
        Ok(v) => v,
        Err(r) => return Ok(Err(r)),
    };
    if !settings.money.explicit_kinds {
        return Ok(Err(Refusal::new(
            ErrorCode::Unsupported,
            "no account kinds are configured",
        )));
    }
    let mut out = Vec::new();
    for def in settings.money.kinds.iter() {
        let held = wallets::held(
            s.connection(),
            Owner::Character(character, def.id),
            settings.currency,
        )?;
        out.push((def.id, held.balance));
    }
    Ok(Ok(out))
}

/// `money.groupBalance`: for a member at the account's minimum grade.
pub(crate) fn group_balance(
    s: &SqliteStorage,
    character: &CharacterId,
    group: &GroupId,
) -> Result<Result<(i64, Currency), Refusal>, Fault> {
    let settings = match settings(s) {
        Ok(v) => v,
        Err(r) => return Ok(Err(r)),
    };
    let Some(account) = settings.money.account(group) else {
        return Ok(Err(invalid("groupId is not a group with an account")));
    };
    let conn = s.connection();
    if !account.manages(wallets::grade_of(conn, character, group)?) {
        return Ok(Err(Refusal::new(
            ErrorCode::PolicyDenied,
            "the group account needs a higher grade",
        )));
    }
    let held = wallets::held(
        conn,
        Owner::Group(group, settings.default_kind()),
        settings.currency,
    )?;
    Ok(Ok((held.balance, settings.currency)))
}
