// SPDX-License-Identifier: GPL-3.0-only
//! `money.payAny`, `money.chargeAny` and `money.balanceAny`:
//! a resource's own pay, charge and balance read, naming a character,
//! online or not, or a group account.
//!
//! The durable calls plan like `money.pay` and `money.charge` in `ops.rs`,
//! with the same first refusals. A group account holds the default kind
//! only and never goes below zero.

use super::ops::{floor_of, line, refused};
use super::wallets::{self, Owner};
use super::{Begun, Head, begin, budget, commit_posted, decline, invalid, settings};
use crate::economy::Settings;
use crate::identity::{SqliteStorage, commit, receipt};
use crate::tx::Transaction;
use fsx_core::money::{HolderBalances, MoneyOutcome};
use fsx_core::outcome::{Fault, Refusal};
use fsx_core::storage::{Actor, Scope};
use fsx_domain::money::{AccountKind, Budget, WALLET_MAX, plan_pair};
use fsx_domain::money_any::{ChargeAny, MONEY_ANY_VERSION, MoneyHolder, PayAny};
use fsx_types::{Amount, CharacterId, EraId, ReceiptReason};
use rusqlite::Connection;
use serde_json::{Value, json};

macro_rules! fresh {
    ($begun:expr) => {
        match $begun {
            Begun::Answered(a) => return Ok(MoneyOutcome::only(a)),
            Begun::Fresh { tx } => tx,
        }
    };
}

/// A resource-level money call runs in a resource's scope only.
fn resource_scope(scope: &Scope) -> Result<(), Fault> {
    match scope.actor {
        Actor::Resource(_) => Ok(()),
        Actor::Account(_) | Actor::Character(_) => Err(Fault::Integrity(
            "a resource-level money call without its resource scope".into(),
        )),
    }
}

/// The kind and floor of `holder`'s wallet: a configured kind of a
/// character (the default without one), or a group's account.
fn account(
    settings: &Settings,
    holder: &MoneyHolder,
    kind: Option<AccountKind>,
) -> Result<(AccountKind, i64), Refusal> {
    let default = settings.default_kind();
    let kind = kind.unwrap_or(default);
    let floor = floor_of(settings, &kind)?;
    match holder {
        MoneyHolder::Character(_) => Ok((kind, floor)),
        MoneyHolder::Group(g) if settings.money.account(g).is_none() => {
            Err(invalid("groupId is not a group with an account"))
        }
        MoneyHolder::Group(_) if kind != default => {
            Err(invalid("a group account holds the default kind only"))
        }
        MoneyHolder::Group(_) => Ok((kind, 0)),
    }
}

fn owner(holder: &MoneyHolder, kind: AccountKind) -> Owner<'_> {
    match holder {
        MoneyHolder::Character(c) => Owner::Character(c, kind),
        MoneyHolder::Group(g) => Owner::Group(g, kind),
    }
}

/// Whether the holder can take part: a character that is active and in
/// the economy; a configured group account always.
fn takes_part(conn: &Connection, holder: &MoneyHolder, s: &Settings) -> Result<bool, Fault> {
    match holder {
        MoneyHolder::Character(c) => wallets::member(conn, c, s.currency, s.default_kind()),
        MoneyHolder::Group(_) => Ok(true),
    }
}

/// The character whose views a change of `holder` reaches.
fn affected(holder: &MoneyHolder) -> Vec<CharacterId> {
    match holder {
        MoneyHolder::Character(c) => vec![c.clone()],
        MoneyHolder::Group(_) => Vec::new(),
    }
}

/// The result both calls share.
fn result(
    holder: &MoneyHolder,
    kind: AccountKind,
    amount: Amount,
    settings: &Settings,
    ledger: &str,
) -> Value {
    let mut v = json!({
        "kind": kind.as_str(),
        "amount": amount.to_string(),
        "currency": settings.currency.as_str(),
        "ledgerId": ledger,
    });
    v[holder.field()] = holder.id().into();
    v
}

/// `money.payAny`: issuance under the caller's budget, which it shares
/// with `money.pay`.
pub(crate) fn pay(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &PayAny,
    allowed: &Budget,
    now: i64,
) -> Result<MoneyOutcome, Fault> {
    resource_scope(scope)?;
    let settings = match settings(s) {
        Ok(v) => v,
        Err(r) => return refused(r),
    };
    let kind = match account(&settings, &input.to, input.kind) {
        Ok((k, _)) => k,
        Err(r) => return refused(r),
    };
    let resource = scope.resource.as_str();
    let spent = match allowed.per_hour {
        Some(_) => budget::spent(s, resource, now)?,
        None => 0,
    };
    let intent = input.intent(settings.default_kind());
    let tx = fresh!(begin(s, scope, era, &intent)?);
    let head = Head {
        command: "money.payAny",
        version: MONEY_ANY_VERSION,
        intent: &intent,
        subject: input.to.id(),
    };
    let currency = settings.currency;
    let to = owner(&input.to, kind);
    let clearing = wallets::held(&tx, Owner::Clearing, currency)?;
    let wallet = wallets::held(&tx, to, currency)?;
    let planned = if takes_part(&tx, &input.to, &settings)? {
        budget::plan(
            clearing.balance,
            wallet.balance,
            input.amount,
            allowed,
            spent,
            settings.floor.get(),
        )
    } else {
        Err(ReceiptReason::RecipientUnavailable)
    };
    let (c, w) = match planned {
        Ok(steps) => steps,
        Err(reason) => {
            let row = decline(&tx, scope, era, &head, reason, now)?;
            commit(tx)?;
            return Ok(MoneyOutcome::only(Ok(receipt(&scope.operation, &row)?)));
        }
    };
    let lines = [
        line(&tx, Owner::Clearing, currency, &clearing, c, now)?,
        line(&tx, to, currency, &wallet, w, now)?,
    ];
    let (row, ledger) = commit_posted(
        &tx,
        scope,
        era,
        &head,
        |ledger| result(&input.to, kind, input.amount, &settings, ledger),
        input.reason.as_str(),
        currency,
        &lines,
        now,
    )?;
    if let MoneyHolder::Character(target) = &input.to {
        budget::paid_character(
            &tx,
            &row,
            &ledger,
            resource,
            target,
            kind,
            input.amount,
            now,
        )?;
    }
    commit(tx)?;
    if let MoneyHolder::Group(_) = &input.to {
        budget::paid_group(s, resource, input.amount, now);
    }
    Ok(MoneyOutcome {
        answer: Ok(receipt(&scope.operation, &row)?),
        affected: affected(&input.to),
        events: Vec::new(),
    })
}

/// The payee of a charge: a group account other than the one charged, or
/// the sink.
fn payee<'a>(settings: &Settings, input: &'a ChargeAny) -> Result<(Owner<'a>, i64), Refusal> {
    let Some(group) = &input.to_group else {
        return Ok((Owner::Sink, i64::MAX));
    };
    if settings.money.account(group).is_none() {
        return Err(invalid("toGroup is not a group with an account"));
    }
    if matches!(&input.from, MoneyHolder::Group(from) if from == group) {
        return Err(invalid("toGroup must be another group than groupId"));
    }
    Ok((Owner::Group(group, settings.default_kind()), WALLET_MAX))
}

/// `money.chargeAny`: a debit credited to a group account or to the sink.
pub(crate) fn charge(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &ChargeAny,
    now: i64,
) -> Result<MoneyOutcome, Fault> {
    resource_scope(scope)?;
    let settings = match settings(s) {
        Ok(v) => v,
        Err(r) => return refused(r),
    };
    let (kind, floor) = match account(&settings, &input.from, input.kind) {
        Ok(v) => v,
        Err(r) => return refused(r),
    };
    let (to, to_max) = match payee(&settings, input) {
        Ok(v) => v,
        Err(r) => return refused(r),
    };
    let intent = input.intent(settings.default_kind());
    let tx = fresh!(begin(s, scope, era, &intent)?);
    let head = Head {
        command: "money.chargeAny",
        version: MONEY_ANY_VERSION,
        intent: &intent,
        subject: input.from.id(),
    };
    let from = owner(&input.from, kind);
    let planned = plan_charge(&tx, &settings, input, (from, floor), (to, to_max))?;
    let (a, b) = match planned {
        Ok(lines) => lines,
        Err(reason) => {
            let row = decline(&tx, scope, era, &head, reason, now)?;
            commit(tx)?;
            return Ok(MoneyOutcome::only(Ok(receipt(&scope.operation, &row)?)));
        }
    };
    let currency = settings.currency;
    let lines = [
        line(&tx, from, currency, &a.0, a.1, now)?,
        line(&tx, to, currency, &b.0, b.1, now)?,
    ];
    let (row, _) = commit_posted(
        &tx,
        scope,
        era,
        &head,
        |ledger| {
            let mut v = result(&input.from, kind, input.amount, &settings, ledger);
            if let Some(g) = &input.to_group {
                v["toGroup"] = g.as_str().into();
            }
            v
        },
        input.reason.as_str(),
        currency,
        &lines,
        now,
    )?;
    commit(tx)?;
    Ok(MoneyOutcome {
        answer: Ok(receipt(&scope.operation, &row)?),
        affected: affected(&input.from),
        events: Vec::new(),
    })
}

/// A wallet as read and its planned step.
type Side = (wallets::Held, fsx_domain::money::Step);

/// Both sides of a charge, or the refusal to record.
fn plan_charge(
    tx: &Transaction<'_>,
    settings: &Settings,
    input: &ChargeAny,
    (from, floor): (Owner<'_>, i64),
    (to, max): (Owner<'_>, i64),
) -> Result<Result<(Side, Side), ReceiptReason>, Fault> {
    if !takes_part(tx, &input.from, settings)? {
        return Ok(Err(ReceiptReason::RecipientUnavailable));
    }
    let from = wallets::held(tx, from, settings.currency)?;
    let to = wallets::held(tx, to, settings.currency)?;
    Ok(
        plan_pair(from.balance, floor, to.balance, max, input.amount)
            .map(|(a, b)| ((from, a), (to, b))),
    )
}

/// `money.balanceAny`: every configured kind of an active character, or a
/// group account's one balance.
pub(crate) fn balances(
    s: &SqliteStorage,
    holder: &MoneyHolder,
) -> Result<Result<HolderBalances, Refusal>, Fault> {
    let settings = match settings(s) {
        Ok(v) => v,
        Err(r) => return Ok(Err(r)),
    };
    let default = settings.default_kind();
    if let Err(r) = account(&settings, holder, None) {
        return Ok(Err(r));
    }
    let conn = s.connection();
    let kinds: Vec<AccountKind> = match holder {
        MoneyHolder::Character(c) if !wallets::active(conn, c)? => {
            return Ok(Err(invalid("unknown character")));
        }
        MoneyHolder::Character(_) => settings.money.kinds.iter().map(|d| d.id).collect(),
        MoneyHolder::Group(_) => vec![default],
    };
    let balances = kinds
        .into_iter()
        .map(|k| wallets::held(conn, owner(holder, k), settings.currency).map(|h| (k, h.balance)))
        .collect::<Result<Vec<_>, Fault>>()?;
    Ok(Ok(HolderBalances {
        holder: holder.clone(),
        balances,
        default,
        currency: settings.currency,
    }))
}
