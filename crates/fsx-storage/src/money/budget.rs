// SPDX-License-Identifier: GPL-3.0-only
//! The pay budget: `money.pay` and `money.payAny`
//! draw on one rolling hour per resource, and both plan here.
//!
//! A payment to a character is a `money_payments` row. A `money.payAny`
//! into a group account has no character to name there: its committed
//! ledger transaction is its record. Those of the window are read from the
//! ledger once, newest first, before the first pay of the process, and
//! kept up to date after each commit; the executor is the only writer.

use crate::cached::Cached;
use crate::identity::{Row, SqliteStorage, expect_one, integrity};
use crate::tx::Transaction;
use fsx_core::outcome::Fault;
use fsx_domain::money::{AccountKind, BUDGET_WINDOW_SECS, Budget, Step, WALLET_MAX, credit, debit};
use fsx_types::{Amount, CharacterId, ReceiptReason};
use rusqlite::{Connection, params};

/// How far the ledger is read back, in seconds: past the window, so a
/// clock set back a little still finds every payment in it.
const LOOK_BACK_SECS: i64 = 2 * BUDGET_WINDOW_SECS;

#[derive(Clone, Debug)]
struct GroupPay {
    resource: String,
    amount: u64,
    at: i64,
}

/// Payments into group accounts within the look-back.
#[derive(Clone, Debug, Default)]
pub(crate) struct GroupPays(Vec<GroupPay>);

impl GroupPays {
    fn spent(&self, resource: &str, now: i64) -> u64 {
        self.0
            .iter()
            .filter(|p| p.resource == resource && p.at > now - BUDGET_WINDOW_SECS)
            .fold(0u64, |sum, p| sum.saturating_add(p.amount))
    }

    fn add(&mut self, resource: &str, amount: Amount, now: i64) {
        self.0.retain(|p| p.at > now - LOOK_BACK_SECS);
        self.0.push(GroupPay {
            resource: resource.to_owned(),
            amount: amount.get(),
            at: now,
        });
    }
}

/// The look-back's payments into group accounts: the ledger walked back
/// from its head, so the read is bounded by the recent transactions.
fn load(conn: &Connection, now: i64) -> Result<GroupPays, Fault> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT t.created_at, CASE WHEN r.command = 'money.payAny' THEN k.resource END, \
             (SELECT e.amount FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
              WHERE e.ledger_id = t.ledger_id AND w.owner_kind = 'group' AND e.amount > 0) \
             FROM ledger_transactions t LEFT JOIN operation_receipts r ON r.key_id = t.key_id \
             LEFT JOIN operation_keys k ON k.key_id = t.key_id ORDER BY t.sequence DESC",
        )
        .map_err(integrity)?;
    let mut rows = stmt.query([]).map_err(integrity)?;
    let mut pays = Vec::new();
    while let Some(row) = rows.next().map_err(integrity)? {
        let at: i64 = row.get(0).map_err(integrity)?;
        if at <= now - LOOK_BACK_SECS {
            break;
        }
        let resource: Option<String> = row.get(1).map_err(integrity)?;
        let amount: Option<i64> = row.get(2).map_err(integrity)?;
        if let (Some(resource), Some(amount)) = (resource, amount) {
            pays.push(GroupPay {
                resource,
                amount: u64::try_from(amount)
                    .map_err(|_| Fault::Integrity("a stored payment is negative".into()))?,
                at,
            });
        }
    }
    Ok(GroupPays(pays))
}

/// What `resource` issued within the budget window ending at `now`, to
/// characters and group accounts together. Ask before the transaction of
/// the pay it bounds: no other writer runs between.
pub(crate) fn spent(s: &mut SqliteStorage, resource: &str, now: i64) -> Result<u64, Fault> {
    if s.group_pays.is_none() {
        s.group_pays = Some(load(&s.conn, now)?);
    }
    let total: i64 = s
        .conn
        .query_row_cached(
            "SELECT coalesce(sum(amount), 0) FROM money_payments \
             WHERE resource = ?1 AND paid_at > ?2",
            params![resource, now - BUDGET_WINDOW_SECS],
            |r| r.get(0),
        )
        .map_err(integrity)?;
    let characters = u64::try_from(total)
        .map_err(|_| Fault::Integrity("stored payments are negative".into()))?;
    let groups = s.group_pays.as_ref().map_or(0, |p| p.spent(resource, now));
    Ok(characters.saturating_add(groups))
}

/// Count a committed payment into a group account.
pub(crate) fn paid_group(s: &mut SqliteStorage, resource: &str, amount: Amount, now: i64) {
    s.group_pays
        .get_or_insert_with(GroupPays::default)
        .add(resource, amount, now);
}

/// Plan an issuance: the budget and the issuance floor
/// (`BUDGET_EXCEEDED`), then the wallet's limit. The clearing wallet's
/// step comes first.
pub(crate) fn plan(
    clearing: i64,
    wallet: i64,
    amount: Amount,
    budget: &Budget,
    spent: u64,
    floor: i64,
) -> Result<(Step, Step), ReceiptReason> {
    budget.allows(spent, amount)?;
    let issued = debit(clearing, amount, floor).map_err(|_| ReceiptReason::BudgetExceeded)?;
    let after = credit(wallet, amount, WALLET_MAX)?;
    Ok((
        Step {
            before: clearing,
            after: issued,
        },
        Step {
            before: wallet,
            after,
        },
    ))
}

/// Record the payment of the receipt `row` to a character.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paid_character(
    tx: &Transaction<'_>,
    row: &Row,
    ledger: &str,
    resource: &str,
    target: &CharacterId,
    kind: AccountKind,
    amount: Amount,
    now: i64,
) -> Result<(), Fault> {
    expect_one(tx.execute_cached(
        "INSERT INTO money_payments \
         (ledger_id, key_id, resource, character_id, kind, amount, paid_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            ledger,
            row.key_id,
            resource,
            target.as_str(),
            kind.as_str(),
            super::stored_amount(amount)?,
            now
        ],
    ))
}
