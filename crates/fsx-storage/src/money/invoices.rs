// SPDX-License-Identifier: GPL-3.0-only
//! Invoices: `invoice.create`, `invoice.pay`, `invoice.cancel` and
//! `invoice.list`, and resource-issued invoices: `invoice.createAny` and
//! `invoice.cancelAny`.
//!
//! An invoice is created open under its creation receipt, whose sequence
//! names it (`inv<sequence>`), and closes once: paid by its recipient (one
//! ledger transaction from the recipient's default kind to the sender's,
//! to the group account it was sent for, or for a resource's invoice
//! without a group to the sink) or cancelled by its sender (a resource's
//! only by that resource). Each change raises `invoice.changed`. Another
//! party's invoice looks exactly like a missing one.

use super::wallets::{self, Owner};
use super::{Begun, Head, actor, begin, commit_plain, commit_posted, decline, invalid, settings};
use crate::cached::Cached;
use crate::economy::Line;
use crate::identity::{SqliteStorage, commit, expect_one, integrity, receipt};
use fsx_core::money::{InvoiceRole, InvoiceView, MoneyEvent, MoneyOutcome};
use fsx_core::outcome::{Fault, Refusal};
use fsx_core::storage::Scope;
use fsx_domain::economy::Currency;
use fsx_domain::groups::GroupId;
use fsx_domain::money::{
    CancelResourceInvoice, CloseInvoice, CreateInvoice, CreateResourceInvoice, INVOICE_VERSION,
    InvoiceAction, InvoiceFacts, InvoiceFrom, InvoiceId, InvoiceStatus, MAX_OPEN_INVOICES,
    RESOURCE_INVOICE_VERSION, WALLET_MAX, plan_cancel_any, plan_close, plan_pair,
};
use fsx_types::{CharacterId, EraId, ReceiptReason, ResourceName};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;

macro_rules! fresh {
    ($begun:expr) => {
        match $begun {
            Begun::Answered(a) => return Ok(MoneyOutcome::only(a)),
            Begun::Fresh { tx } => tx,
        }
    };
}

/// `invoice.create` by the actor.
pub(crate) fn create(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &CreateInvoice,
    now: i64,
) -> Result<MoneyOutcome, Fault> {
    let settings = match settings(s) {
        Ok(v) => v,
        Err(r) => return Ok(MoneyOutcome::only(Err(r))),
    };
    let me = actor(scope)?.clone();
    if input.to == me {
        return Ok(MoneyOutcome::only(Err(invalid(
            "a character cannot invoice itself",
        ))));
    }
    let account = match &input.from_group {
        None => None,
        Some(g) => match settings.money.account(g) {
            Some(a) => Some(a),
            None => {
                return Ok(MoneyOutcome::only(Err(invalid(
                    "fromGroup is not a group with an account",
                ))));
            }
        },
    };
    let intent = input.intent();
    let tx = fresh!(begin(s, scope, era, &intent)?);
    let head = Head {
        command: "invoice.create",
        version: INVOICE_VERSION,
        intent: &intent,
        subject: input.to.as_str(),
    };
    let allowed = match (&input.from_group, account) {
        (Some(g), Some(a)) => a.manages(wallets::grade_of(&tx, &me, g)?),
        _ => true,
    };
    let decided = if !allowed {
        Err(ReceiptReason::PolicyDenied)
    } else if !wallets::member(&tx, &input.to, settings.currency, settings.default_kind())? {
        Err(ReceiptReason::RecipientUnavailable)
    } else if open_count(&tx, &input.to)? >= MAX_OPEN_INVOICES {
        Err(ReceiptReason::LimitExceeded)
    } else {
        Ok(())
    };
    let currency = settings.currency;
    let (row, events) = match decided {
        Err(reason) => (decline(&tx, scope, era, &head, reason, now)?, Vec::new()),
        Ok(()) => {
            let mut invoice = None;
            let row = commit_plain(
                &tx,
                scope,
                era,
                &head,
                |sequence| {
                    let id = InvoiceId::from_sequence(u64::try_from(sequence).unwrap_or(0));
                    let mut v = json!({
                        "invoiceId": id.as_str(),
                        "status": "open",
                        "toCharacterId": input.to.as_str(),
                        "amount": input.amount.to_string(),
                        "currency": currency.as_str(),
                        "reason": input.reason.as_str(),
                    });
                    if let Some(g) = &input.from_group {
                        v["fromGroup"] = g.as_str().into();
                    }
                    invoice = Some(id);
                    v
                },
                now,
            )?;
            let id = invoice.ok_or_else(|| Fault::Integrity("invoice ID not built".into()))?;
            expect_one(tx.execute_cached(
                "INSERT INTO invoices (invoice_id, sequence, key_id, sender_id, group_id, \
                 recipient_id, amount, currency, reason, status, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'open', ?10)",
                params![
                    id.as_str(),
                    row.sequence,
                    row.key_id,
                    me.as_str(),
                    input.from_group.as_ref().map(GroupId::as_str),
                    input.to.as_str(),
                    super::stored_amount(input.amount)?,
                    currency.as_str(),
                    input.reason.as_str(),
                    now
                ],
            ))?;
            let event = MoneyEvent::Invoice {
                invoice: id,
                status: InvoiceStatus::Open,
                from: InvoiceFrom::Character(me.clone()),
                label: None,
                to: input.to.clone(),
                group: input.from_group.clone(),
            };
            (row, vec![event])
        }
    };
    commit(tx)?;
    Ok(MoneyOutcome {
        answer: Ok(receipt(&scope.operation, &row)?),
        affected: Vec::new(),
        events,
    })
}

/// Open invoices `character` holds as recipient.
fn open_count(conn: &Connection, character: &CharacterId) -> Result<u32, Fault> {
    conn.query_row_cached(
        "SELECT count(*) FROM invoices WHERE recipient_id = ?1 AND status = 'open'",
        [character.as_str()],
        |r| r.get(0),
    )
    .map_err(integrity)
}

/// A stored invoice's terms.
struct Stored {
    facts: InvoiceFacts,
    label: Option<String>,
    group: Option<GroupId>,
    amount: fsx_types::Amount,
    currency: String,
    reason: String,
}

/// A stored sender or issuer as [`InvoiceFrom`]; exactly one is set.
fn from_of(sender: Option<&str>, issuer: Option<&str>) -> Option<InvoiceFrom> {
    match (sender, issuer) {
        (Some(c), None) => CharacterId::parse(c).ok().map(InvoiceFrom::Character),
        (None, Some(r)) => ResourceName::parse(r).ok().map(InvoiceFrom::Resource),
        _ => None,
    }
}

fn load(conn: &Connection, id: &InvoiceId) -> Result<Option<Stored>, Fault> {
    #[allow(clippy::type_complexity)]
    let row: Option<(
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
        i64,
        String,
        String,
        String,
    )> = conn
        .query_row_cached(
            "SELECT sender_id, issuer, from_label, recipient_id, group_id, amount, currency, \
             reason, status FROM invoices WHERE invoice_id = ?1",
            [id.as_str()],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            },
        )
        .optional()
        .map_err(integrity)?;
    let Some((sender, issuer, label, recipient, group, amount, currency, reason, status)) = row
    else {
        return Ok(None);
    };
    let bad = || Fault::Integrity("stored invoice is invalid".into());
    Ok(Some(Stored {
        facts: InvoiceFacts {
            from: from_of(sender.as_deref(), issuer.as_deref()).ok_or_else(bad)?,
            recipient: CharacterId::parse(&recipient).map_err(|_| bad())?,
            status: InvoiceStatus::parse(&status).ok_or_else(bad)?,
        },
        label,
        group: group
            .map(|g| GroupId::parse(&g).map_err(|_| bad()))
            .transpose()?,
        amount: u64::try_from(amount)
            .ok()
            .and_then(|a| fsx_types::Amount::new(a).ok())
            .ok_or_else(bad)?,
        currency,
        reason,
    }))
}

/// `invoice.pay` by its recipient or `invoice.cancel` by its sender.
pub(crate) fn close(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &CloseInvoice,
    now: i64,
) -> Result<MoneyOutcome, Fault> {
    let settings = match settings(s) {
        Ok(v) => v,
        Err(r) => return Ok(MoneyOutcome::only(Err(r))),
    };
    let me = actor(scope)?.clone();
    let intent = input.intent();
    let tx = fresh!(begin(s, scope, era, &intent)?);
    let head = Head {
        command: input.action.command(),
        version: INVOICE_VERSION,
        intent: &intent,
        subject: input.invoice.as_str(),
    };
    let stored = load(&tx, &input.invoice)?;
    let Some(decided) = plan_close(stored.as_ref().map(|s| &s.facts), input.action, &me) else {
        // Unknown to this actor: nothing is recorded.
        return Ok(MoneyOutcome::only(Err(invalid("no such invoice"))));
    };
    let stored = stored.ok_or_else(|| Fault::Integrity("planned invoice vanished".into()))?;
    let currency = settings.currency;
    if stored.currency != currency.as_str() {
        return Err(Fault::Integrity(
            "an invoice is not in the configured currency".into(),
        ));
    }
    let closed = |status: InvoiceStatus| closed_event(&input.invoice, &stored, status);
    let (row, affected, events) = match (decided, input.action) {
        (Err(reason), _) => (
            decline(&tx, scope, era, &head, reason, now)?,
            Vec::new(),
            Vec::new(),
        ),
        (Ok(()), InvoiceAction::Cancel) => {
            let row = commit_plain(
                &tx,
                scope,
                era,
                &head,
                |_| json!({"invoiceId": input.invoice.as_str(), "status": "cancelled"}),
                now,
            )?;
            mark(
                &tx,
                &input.invoice,
                InvoiceStatus::Cancelled,
                row.key_id,
                None,
                now,
            )?;
            (row, Vec::new(), vec![closed(InvoiceStatus::Cancelled)])
        }
        (Ok(()), InvoiceAction::Pay) => pay(
            &tx, scope, era, &head, &settings, &me, &stored, input, currency, now,
        )
        .map(|(row, affected)| (row, affected, vec![closed(InvoiceStatus::Paid)]))
        .or_else(|e| match e {
            Paid::Declined(reason) => decline(&tx, scope, era, &head, reason, now)
                .map(|row| (row, Vec::new(), Vec::new())),
            Paid::Fault(f) => Err(f),
        })?,
    };
    commit(tx)?;
    Ok(MoneyOutcome {
        answer: Ok(receipt(&scope.operation, &row)?),
        affected,
        events,
    })
}

fn closed_event(invoice: &InvoiceId, stored: &Stored, status: InvoiceStatus) -> MoneyEvent {
    MoneyEvent::Invoice {
        invoice: invoice.clone(),
        status,
        from: stored.facts.from.clone(),
        label: stored.label.clone(),
        to: stored.facts.recipient.clone(),
        group: stored.group.clone(),
    }
}

enum Paid {
    Declined(ReceiptReason),
    Fault(Fault),
}

impl From<Fault> for Paid {
    fn from(f: Fault) -> Paid {
        Paid::Fault(f)
    }
}

/// The payment of an open invoice: payer's default kind to the sender's,
/// to the group account, or for a resource's invoice without a group to
/// the sink.
#[allow(clippy::too_many_arguments)]
fn pay(
    tx: &crate::tx::Transaction<'_>,
    scope: &Scope,
    era: &EraId,
    head: &Head<'_>,
    settings: &crate::economy::Settings,
    me: &CharacterId,
    stored: &Stored,
    input: &CloseInvoice,
    currency: Currency,
    now: i64,
) -> Result<(crate::identity::Row, Vec<CharacterId>), Paid> {
    let default = settings.default_kind();
    let from_owner = Owner::Character(me, default);
    let (to_owner, to_max) = match (&stored.group, &stored.facts.from) {
        // A group whose account was configured away cannot be paid.
        (Some(g), _) if settings.money.account(g).is_none() => {
            return Err(Paid::Declined(ReceiptReason::RecipientUnavailable));
        }
        (Some(g), _) => (Owner::Group(g, default), WALLET_MAX),
        (None, InvoiceFrom::Resource(_)) => (Owner::Sink, i64::MAX),
        (None, InvoiceFrom::Character(sender)) => {
            if !wallets::member(tx, sender, currency, default)? {
                return Err(Paid::Declined(ReceiptReason::RecipientUnavailable));
            }
            (Owner::Character(sender, default), WALLET_MAX)
        }
    };
    let from = wallets::held(tx, from_owner, currency)?;
    let to = wallets::held(tx, to_owner, currency)?;
    let (a, b) =
        plan_pair(from.balance, 0, to.balance, to_max, stored.amount).map_err(Paid::Declined)?;
    let lines = [
        Line {
            wallet: wallets::ensure(tx, from_owner, currency, &from, now)?,
            before: a.before,
            after: a.after,
        },
        Line {
            wallet: wallets::ensure(tx, to_owner, currency, &to, now)?,
            before: b.before,
            after: b.after,
        },
    ];
    let result = |ledger: &str| {
        json!({
            "invoiceId": input.invoice.as_str(),
            "status": "paid",
            "amount": stored.amount.to_string(),
            "currency": currency.as_str(),
            "ledgerId": ledger,
        })
    };
    let (row, ledger) = commit_posted(
        tx,
        scope,
        era,
        head,
        result,
        &stored.reason,
        currency,
        &lines,
        now,
    )?;
    mark(
        tx,
        &input.invoice,
        InvoiceStatus::Paid,
        row.key_id,
        Some(&ledger),
        now,
    )?;
    let mut affected = vec![me.clone()];
    if let (None, InvoiceFrom::Character(sender)) = (&stored.group, &stored.facts.from) {
        affected.push(sender.clone());
    }
    Ok((row, affected))
}

fn mark(
    tx: &crate::tx::Transaction<'_>,
    id: &InvoiceId,
    status: InvoiceStatus,
    key_id: i64,
    ledger: Option<&str>,
    now: i64,
) -> Result<(), Fault> {
    expect_one(tx.execute_cached(
        "UPDATE invoices SET status = ?1, closed_key_id = ?2, ledger_id = ?3, closed_at = ?4 \
         WHERE invoice_id = ?5 AND status = 'open'",
        params![status.as_str(), key_id, ledger, now, id.as_str()],
    ))
}

/// `invoice.list`: up to `limit` of the character's received or sent
/// invoices, newest first, created before `before` when given.
pub(crate) fn list(
    s: &SqliteStorage,
    character: &CharacterId,
    role: InvoiceRole,
    before: Option<u64>,
    limit: u32,
) -> Result<Result<Vec<InvoiceView>, Refusal>, Fault> {
    if let Err(r) = settings(s) {
        return Ok(Err(r));
    }
    let column = match role {
        InvoiceRole::Received => "recipient_id",
        InvoiceRole::Sent => "sender_id",
    };
    let sql = format!(
        "SELECT invoice_id, sequence, sender_id, issuer, from_label, group_id, recipient_id, \
         amount, currency, reason, status, created_at, closed_at FROM invoices \
         WHERE {column} = ?1 AND (?2 IS NULL OR sequence < ?2) ORDER BY sequence DESC LIMIT ?3"
    );
    let before = before.map(|b| i64::try_from(b).unwrap_or(i64::MAX));
    let mut stmt = s.connection().prepare_cached(&sql).map_err(integrity)?;
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        String,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        i64,
        String,
        String,
        String,
        i64,
        Option<i64>,
    )> = stmt
        .query_map(params![character.as_str(), before, limit], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
                r.get(10)?,
                r.get(11)?,
                r.get(12)?,
            ))
        })
        .map_err(integrity)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(integrity)?;
    let bad = || Fault::Integrity("stored invoice is invalid".into());
    rows.into_iter()
        .map(
            |(
                id,
                sequence,
                sender,
                issuer,
                label,
                group,
                to,
                amount,
                currency,
                reason,
                status,
                created,
                closed,
            )| {
                Ok(InvoiceView {
                    invoice: InvoiceId::parse(&id).map_err(|_| bad())?,
                    sequence: u64::try_from(sequence).map_err(|_| bad())?,
                    from: from_of(sender.as_deref(), issuer.as_deref()).ok_or_else(bad)?,
                    label,
                    group: group
                        .map(|g| GroupId::parse(&g).map_err(|_| bad()))
                        .transpose()?,
                    to: CharacterId::parse(&to).map_err(|_| bad())?,
                    amount: u64::try_from(amount).map_err(|_| bad())?,
                    currency: Currency::parse(&currency).map_err(|_| bad())?,
                    reason,
                    status: InvoiceStatus::parse(&status).ok_or_else(bad)?,
                    created_ms: created.saturating_mul(1000),
                    closed_ms: closed.map(|c| c.saturating_mul(1000)),
                })
            },
        )
        .collect::<Result<Vec<_>, Fault>>()
        .map(Ok)
}

/// `invoice.createAny`: an invoice the calling resource issues in its own
/// scope, payable into a group account or the sink.
pub(crate) fn create_any(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &CreateResourceInvoice,
    now: i64,
) -> Result<MoneyOutcome, Fault> {
    let settings = match settings(s) {
        Ok(v) => v,
        Err(r) => return Ok(MoneyOutcome::only(Err(r))),
    };
    if let Some(g) = &input.to_group
        && settings.money.account(g).is_none()
    {
        return Ok(MoneyOutcome::only(Err(invalid(
            "toGroup is not a group with an account",
        ))));
    }
    let intent = input.intent();
    let tx = fresh!(begin(s, scope, era, &intent)?);
    let head = Head {
        command: "invoice.createAny",
        version: RESOURCE_INVOICE_VERSION,
        intent: &intent,
        subject: input.to.as_str(),
    };
    let currency = settings.currency;
    let decided = if !wallets::member(&tx, &input.to, currency, settings.default_kind())? {
        Err(ReceiptReason::RecipientUnavailable)
    } else if open_count(&tx, &input.to)? >= MAX_OPEN_INVOICES {
        Err(ReceiptReason::LimitExceeded)
    } else {
        Ok(())
    };
    let issuer = &scope.resource;
    let (row, events) = match decided {
        Err(reason) => (decline(&tx, scope, era, &head, reason, now)?, Vec::new()),
        Ok(()) => {
            let mut invoice = None;
            let row = commit_plain(
                &tx,
                scope,
                era,
                &head,
                |sequence| {
                    let id = InvoiceId::from_sequence(u64::try_from(sequence).unwrap_or(0));
                    let mut v = json!({
                        "invoiceId": id.as_str(),
                        "status": "open",
                        "toCharacterId": input.to.as_str(),
                        "amount": input.amount.to_string(),
                        "currency": currency.as_str(),
                        "reason": input.reason.as_str(),
                        "fromResource": issuer.as_str(),
                        "fromLabel": input.from_label.as_str(),
                    });
                    if let Some(g) = &input.to_group {
                        v["toGroup"] = g.as_str().into();
                    }
                    invoice = Some(id);
                    v
                },
                now,
            )?;
            let id = invoice.ok_or_else(|| Fault::Integrity("invoice ID not built".into()))?;
            expect_one(tx.execute_cached(
                "INSERT INTO invoices (invoice_id, sequence, key_id, sender_id, issuer, \
                 from_label, group_id, recipient_id, amount, currency, reason, status, created_at) \
                 VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'open', ?11)",
                params![
                    id.as_str(),
                    row.sequence,
                    row.key_id,
                    issuer.as_str(),
                    input.from_label.as_str(),
                    input.to_group.as_ref().map(GroupId::as_str),
                    input.to.as_str(),
                    super::stored_amount(input.amount)?,
                    currency.as_str(),
                    input.reason.as_str(),
                    now
                ],
            ))?;
            let event = MoneyEvent::Invoice {
                invoice: id,
                status: InvoiceStatus::Open,
                from: InvoiceFrom::Resource(issuer.clone()),
                label: Some(input.from_label.as_str().to_owned()),
                to: input.to.clone(),
                group: input.to_group.clone(),
            };
            (row, vec![event])
        }
    };
    commit(tx)?;
    Ok(MoneyOutcome {
        answer: Ok(receipt(&scope.operation, &row)?),
        affected: Vec::new(),
        events,
    })
}

/// `invoice.cancelAny` of an open invoice the calling resource issued; any
/// other looks missing.
pub(crate) fn cancel_any(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &CancelResourceInvoice,
    now: i64,
) -> Result<MoneyOutcome, Fault> {
    if let Err(r) = settings(s) {
        return Ok(MoneyOutcome::only(Err(r)));
    }
    let intent = input.intent();
    let tx = fresh!(begin(s, scope, era, &intent)?);
    let head = Head {
        command: "invoice.cancelAny",
        version: RESOURCE_INVOICE_VERSION,
        intent: &intent,
        subject: input.invoice.as_str(),
    };
    let stored = load(&tx, &input.invoice)?;
    let Some(decided) = plan_cancel_any(stored.as_ref().map(|s| &s.facts), &scope.resource) else {
        return Ok(MoneyOutcome::only(Err(invalid("no such invoice"))));
    };
    let stored = stored.ok_or_else(|| Fault::Integrity("planned invoice vanished".into()))?;
    let (row, events) = match decided {
        Err(reason) => (decline(&tx, scope, era, &head, reason, now)?, Vec::new()),
        Ok(()) => {
            let row = commit_plain(
                &tx,
                scope,
                era,
                &head,
                |_| json!({"invoiceId": input.invoice.as_str(), "status": "cancelled"}),
                now,
            )?;
            mark(
                &tx,
                &input.invoice,
                InvoiceStatus::Cancelled,
                row.key_id,
                None,
                now,
            )?;
            let event = closed_event(&input.invoice, &stored, InvoiceStatus::Cancelled);
            (row, vec![event])
        }
    };
    commit(tx)?;
    Ok(MoneyOutcome {
        answer: Ok(receipt(&scope.operation, &row)?),
        affected: Vec::new(),
        events,
    })
}
