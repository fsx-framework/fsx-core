// SPDX-License-Identifier: GPL-3.0-only
//! Payroll: each interval pays every selected character the salary of its job
//! grade (the primary of type `job`) into its default kind, and off duty the
//! grade's `off_duty_pay` or else the off-duty ratio of the salary, from
//! issuance or from the job group's account.
//!
//! One run is one durable operation keyed by its interval start: one
//! transaction holding a committed `money.payroll` receipt, the
//! `payroll_runs` row (its primary key is the interval start, so a run
//! never repeats) and one ledger transaction (code `payroll`, reason
//! `payroll`, its own sequence) per payment, each with its
//! `payroll_payments` row. A payment that cannot be made (the group
//! account is short or missing, issuance would pass the clearing floor,
//! the balance limit) is skipped and audited as `money.payroll.skipped`.
//! A crash before commit leaves nothing, so the run is tried again in the
//! same interval; after commit it is never tried again.
//!
//! The operation key follows the drop-closing pattern: actor kind
//! `account` with the reserved actor `payroll:<interval start>` (a colon
//! is never part of an account ID) and the operator resource.

use super::wallets::{self, Held, Owner};
use crate::cached::Cached;
use crate::economy::{Line, Settings, ledger_id, post};
use crate::identity::{Entry, Key, SqliteStorage, commit, expect_one, integrity, record_key};
use crate::inventory::issue::OPERATOR;
use crate::tx::Transaction;
use fsx_core::money::{MoneyEvent, PayrollCandidate, PayrollOutcome};
use fsx_core::outcome::{Fault, Status};
use fsx_domain::groups::{Grade, GroupId};
use fsx_domain::money::{
    PAYROLL_VERSION, PayrollSettings, PayrollSkip, PayrollSource, WALLET_MAX, credit, debit,
    pay_due,
};
use fsx_types::{Amount, CharacterId, EraId, OperationId};
use rusqlite::{Connection, params};
use serde_json::json;
use std::collections::BTreeMap;

/// The reserved operation-key actor of the run for `interval_start`.
pub fn actor(interval_start: i64) -> String {
    format!("payroll:{interval_start}")
}

/// The run's operation ID in `era`: SHA-256 over the interval start.
pub fn operation(era: &EraId, interval_start: i64) -> Result<OperationId, Fault> {
    let start = interval_start.to_string();
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for part in ["fsx-payroll", start.as_str()] {
        ctx.update(&(part.len() as u64).to_be_bytes());
        ctx.update(part.as_bytes());
    }
    let hex: String = ctx
        .finish()
        .as_ref()
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect();
    OperationId::parse(&format!("op.{}.{hex}", era.as_str()))
        .map_err(|e| Fault::Integrity(format!("payroll operation ID: {e}")))
}

/// One planned payment.
#[cfg_attr(debug_assertions, derive(Debug, PartialEq))]
struct Payment {
    character: CharacterId,
    group: GroupId,
    grade: Grade,
    amount: u64,
    on_duty: bool,
    /// The source wallet's balance before and after this payment.
    source: (i64, i64),
}

/// One skipped payment, for the audit.
#[cfg_attr(debug_assertions, derive(Debug, PartialEq))]
struct Skip {
    character: CharacterId,
    group: GroupId,
    grade: Grade,
    amount: u64,
    why: PayrollSkip,
}

/// The source wallet of a payment, owned so the plan can outlive borrows.
#[derive(Clone)]
#[cfg_attr(debug_assertions, derive(Debug, PartialEq))]
enum Source {
    Clearing,
    Group(GroupId),
}

/// Run the payroll of the interval starting at `start` once.
pub(crate) fn run(
    s: &mut SqliteStorage,
    era: &EraId,
    start: i64,
    candidates: &[PayrollCandidate],
    now: i64,
) -> Result<PayrollOutcome, Fault> {
    let Some(settings) = s.economy() else {
        return Ok(PayrollOutcome::default());
    };
    let Some(payroll) = settings.money.payroll else {
        return Ok(PayrollOutcome::default());
    };
    if s.payroll_considered == Some(start) || s.low_space().is_some() {
        return Ok(PayrollOutcome::default());
    }
    // A read-only pass first: a tick with nobody owed writes nothing and
    // arms no fault point, and a character selected later in the interval
    // is still paid in it. The single writer (the world lock and this
    // executor's one connection) means nothing writes between this plan and
    // the transaction, so the transaction writes this plan; `write` still
    // checks each source balance it debits, and debug builds plan again
    // inside the transaction and require the same plan.
    if has_run(s.connection(), start)? {
        s.payroll_considered = Some(start);
        return Ok(PayrollOutcome::default());
    }
    let (payments, skips) = plan(s.connection(), &settings, &payroll, candidates)?;
    if payments.is_empty() && skips.is_empty() {
        return Ok(PayrollOutcome::default());
    }
    let tx = match s.begin()? {
        Ok(tx) => tx,
        // Busy: the next tick tries again.
        Err(_) => return Ok(PayrollOutcome::default()),
    };
    if has_run(&tx, start)? {
        return Err(Fault::Integrity(
            "a payroll run appeared outside the executor".into(),
        ));
    }
    #[cfg(debug_assertions)]
    {
        let (again, skipped) = plan(&tx, &settings, &payroll, candidates)?;
        assert!(
            again == payments && skipped == skips,
            "the payroll plan changed between its read-only pass and its transaction"
        );
    }
    let outcome = write(&tx, era, &settings, &payroll, start, &payments, &skips, now)?;
    commit(tx)?;
    s.payroll_considered = Some(start);
    Ok(outcome)
}

/// Whether the interval starting at `start` has run.
fn has_run(conn: &Connection, start: i64) -> Result<bool, Fault> {
    conn.query_row_cached(
        "SELECT count(*) FROM payroll_runs WHERE interval_start = ?1",
        [start],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .map_err(integrity)
}

/// The planned payments with their sources, and the skips.
type Plan = (Vec<(Payment, Source)>, Vec<Skip>);

/// Decide every payment and skip in character order, tracking each source
/// wallet's balance across the run.
fn plan(
    tx: &Connection,
    settings: &Settings,
    payroll: &PayrollSettings,
    candidates: &[PayrollCandidate],
) -> Result<Plan, Fault> {
    let currency = settings.currency;
    let default = settings.default_kind();
    let mut sources: BTreeMap<Option<GroupId>, i64> = BTreeMap::new();
    let mut payments = Vec::new();
    let mut skips = Vec::new();
    let mut sorted: Vec<&PayrollCandidate> = candidates.iter().collect();
    sorted.sort_by(|a, b| a.character.cmp(&b.character));
    sorted.dedup_by(|a, b| a.character == b.character);
    for c in sorted {
        let Some((group, grade)) = wallets::primary(tx, &c.character)? else {
            continue;
        };
        // A paused character is not paid.
        if super::pause::paused(tx, &c.character)? {
            continue;
        }
        let due = pay_due(
            settings.money.salary(&group, grade),
            settings.money.off_duty_pay(&group, grade),
            c.on_duty,
            payroll.off_duty_ratio,
        );
        let Ok(amount) = Amount::new(due) else {
            continue;
        };
        let skip = |why| Skip {
            character: c.character.clone(),
            group: group.clone(),
            grade,
            amount: due,
            why,
        };
        let source = match payroll.source {
            PayrollSource::Issuance => Source::Clearing,
            PayrollSource::Group if settings.money.account(&group).is_some() => {
                Source::Group(group.clone())
            }
            PayrollSource::Group => {
                skips.push(skip(PayrollSkip::NoAccount));
                continue;
            }
        };
        let key = match &source {
            Source::Clearing => None,
            Source::Group(g) => Some(g.clone()),
        };
        let before = match sources.get(&key) {
            Some(b) => *b,
            None => {
                let held = match &source {
                    Source::Clearing => wallets::held(tx, Owner::Clearing, currency)?,
                    Source::Group(g) => wallets::held(tx, Owner::Group(g, default), currency)?,
                };
                held.balance
            }
        };
        let after = match (
            &source,
            debit(before, amount, source_floor(&source, settings)),
        ) {
            (_, Ok(a)) => a,
            (Source::Clearing, Err(_)) => {
                skips.push(skip(PayrollSkip::IssuanceFloor));
                continue;
            }
            (Source::Group(_), Err(_)) => {
                skips.push(skip(PayrollSkip::GroupShort));
                continue;
            }
        };
        let mine = wallets::held(tx, Owner::Character(&c.character, default), currency)?;
        if credit(mine.balance, amount, WALLET_MAX).is_err() {
            skips.push(skip(PayrollSkip::LimitExceeded));
            continue;
        }
        sources.insert(key, after);
        payments.push((
            Payment {
                character: c.character.clone(),
                group: group.clone(),
                grade,
                amount: due,
                on_duty: c.on_duty,
                source: (before, after),
            },
            source,
        ));
    }
    Ok((payments, skips))
}

fn source_floor(source: &Source, settings: &Settings) -> i64 {
    match source {
        Source::Clearing => settings.floor.get(),
        Source::Group(_) => 0,
    }
}

/// Record the run, its payments and its skips.
#[allow(clippy::too_many_arguments)]
fn write(
    tx: &Transaction<'_>,
    era: &EraId,
    settings: &Settings,
    payroll: &PayrollSettings,
    start: i64,
    payments: &[(Payment, Source)],
    skips: &[Skip],
    now: i64,
) -> Result<PayrollOutcome, Fault> {
    let currency = settings.currency;
    let default = settings.default_kind();
    let who = actor(start);
    let operation = operation(era, start)?;
    let key = Key {
        kind: "account",
        actor: &who,
        resource: OPERATOR,
        operation: operation.as_str(),
    };
    let total = payments
        .iter()
        .try_fold(0u64, |t, (p, _)| t.checked_add(p.amount))
        .ok_or_else(|| Fault::Integrity("payroll total overflows".into()))?;
    let intent = format!("[\"money.payroll\",\"{PAYROLL_VERSION}\",\"{start}\"]");
    let result = json!({
        "intervalStart": start.to_string(),
        "source": payroll.source.as_str(),
        "paid": payments.len(),
        "total": total.to_string(),
        "currency": currency.as_str(),
        "skipped": skips.len(),
    })
    .to_string();
    let subject = start.to_string();
    let row = record_key(
        tx,
        key,
        era,
        &Entry {
            command: "money.payroll",
            version: PAYROLL_VERSION,
            intent: Some(&intent),
            status: Status::Committed,
            reason: None,
            result: Some(&result),
            subject: Some(&subject),
        },
        now,
    )?;
    expect_one(tx.execute_cached(
        "INSERT INTO payroll_runs (interval_start, key_id, source, ran_at) VALUES (?1, ?2, ?3, ?4)",
        params![start, row.key_id, payroll.source.as_str(), now],
    ))?;
    let mut outcome = PayrollOutcome {
        ran: true,
        ..PayrollOutcome::default()
    };
    for (p, source) in payments {
        let (before, after) = p.source;
        let held_source: Held = match source {
            Source::Clearing => wallets::held(tx, Owner::Clearing, currency)?,
            Source::Group(g) => wallets::held(tx, Owner::Group(g, default), currency)?,
        };
        if held_source.balance != before {
            return Err(Fault::Integrity(
                "payroll source moved during its run".into(),
            ));
        }
        let source_id = match source {
            Source::Clearing => wallets::ensure(tx, Owner::Clearing, currency, &held_source, now)?,
            Source::Group(g) => {
                wallets::ensure(tx, Owner::Group(g, default), currency, &held_source, now)?
            }
        };
        let owner = Owner::Character(&p.character, default);
        let mine = wallets::held(tx, owner, currency)?;
        let amount =
            i64::try_from(p.amount).map_err(|_| Fault::Integrity("a salary exceeds i64".into()))?;
        let credited = mine
            .balance
            .checked_add(amount)
            .ok_or_else(|| Fault::Integrity("a planned payroll credit overflows".into()))?;
        let mine_id = wallets::ensure(tx, owner, currency, &mine, now)?;
        let sequence = crate::identity::next_sequence(tx)?;
        let ledger = ledger_id(sequence);
        super::insert_payroll_ledger(tx, &ledger, sequence, row.key_id, currency, now)?;
        post(
            tx,
            &ledger,
            &[
                Line {
                    wallet: source_id,
                    before,
                    after,
                },
                Line {
                    wallet: mine_id,
                    before: mine.balance,
                    after: credited,
                },
            ],
        )?;
        expect_one(tx.execute_cached(
            "INSERT INTO payroll_payments (ledger_id, interval_start, character_id, group_id, \
             grade, amount, on_duty) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                ledger,
                start,
                p.character.as_str(),
                p.group.as_str(),
                p.grade.get(),
                amount,
                p.on_duty
            ],
        ))?;
        outcome.paid.push(p.character.clone());
        outcome.events.push(MoneyEvent::Payroll {
            character: p.character.clone(),
            group: p.group.clone(),
            grade: p.grade,
            amount: p.amount,
            on_duty: p.on_duty,
            interval_start: start,
            ledger,
        });
    }
    for skip in skips {
        let subject = json!({
            "intervalStart": start.to_string(),
            "characterId": skip.character.as_str(),
            "groupId": skip.group.as_str(),
            "grade": skip.grade.get(),
            "amount": skip.amount.to_string(),
            "reason": skip.why.as_str(),
        })
        .to_string();
        expect_one(tx.execute_cached(
            "INSERT INTO audit_events (sequence, action, subject, at) \
             VALUES (NULL, 'money.payroll.skipped', ?1, ?2)",
            params![subject, now],
        ))?;
    }
    Ok(outcome)
}
