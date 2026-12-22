// SPDX-License-Identifier: GPL-3.0-only
//! `money.changed`: every posting to a character, group or joint account
//! wallet in the ledger transactions after a sequence, read back after their
//! commit, with the balance right after each. The executor asks after every
//! job that may post money, so each committed transaction is read once, by
//! the job that committed it.

use crate::cached::Cached;
use crate::identity::{SqliteStorage, integrity};
use fsx_core::money::{Holder, MoneyChange};
use fsx_core::outcome::Fault;
use fsx_domain::groups::GroupId;
use fsx_domain::joint::JointAccountId;
use fsx_domain::money::{AccountKind, Counterparty};
use fsx_types::CharacterId;
use std::collections::HashMap;

fn bad(what: &str) -> Fault {
    Fault::Integrity(format!("stored ledger has an invalid {what}"))
}

/// The newest ledger sequence, 0 for none.
pub(crate) fn head(s: &SqliteStorage) -> Result<u64, Fault> {
    let n: i64 = s
        .connection()
        .query_row_cached(
            "SELECT coalesce(max(sequence), 0) FROM ledger_transactions",
            [],
            |r| r.get(0),
        )
        .map_err(integrity)?;
    u64::try_from(n).map_err(|_| bad("sequence"))
}

fn counterparty(stored: &str) -> Option<Counterparty> {
    Some(match stored {
        "self" => Counterparty::Own,
        "character" => Counterparty::Character,
        "group" => Counterparty::Group,
        "merchant" => Counterparty::Merchant,
        "clearing" => Counterparty::Issuance,
        "sink" => Counterparty::Sink,
        "account" => Counterparty::Account,
        _ => return None,
    })
}

type Raw = (
    i64,
    String,
    String,
    i64,
    i64,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    Option<String>,
    Option<String>,
);

/// Every holder posting after `after`, in sequence and line order.
pub(crate) fn since(s: &SqliteStorage, after: u64) -> Result<Vec<MoneyChange>, Fault> {
    let after = i64::try_from(after).map_err(|_| bad("sequence"))?;
    let mut stmt = s
        .connection()
        .prepare_cached(
            "SELECT t.sequence, t.ledger_id, t.reason, e.amount, w.wallet_id, w.owner_kind, \
             w.character_id, w.group_id, w.account_id, w.kind, w.balance, \
             (SELECT CASE WHEN w2.owner_kind = 'character' AND w2.character_id = w.character_id \
                 THEN 'self' ELSE w2.owner_kind END \
              FROM ledger_entries e2 JOIN wallets w2 ON w2.wallet_id = e2.wallet_id \
              WHERE e2.ledger_id = e.ledger_id AND e2.line <> e.line ORDER BY e2.line LIMIT 1), \
             CASE WHEN k.actor_kind = 'character' THEN k.actor_id END \
             FROM ledger_transactions t JOIN ledger_entries e ON e.ledger_id = t.ledger_id \
             JOIN wallets w ON w.wallet_id = e.wallet_id \
             LEFT JOIN operation_keys k ON k.key_id = t.key_id \
             WHERE t.sequence > ?1 AND w.owner_kind IN ('character', 'group', 'account') \
             ORDER BY t.sequence, e.line",
        )
        .map_err(integrity)?;
    let rows: Vec<Raw> = stmt
        .query_map([after], |r| {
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
        .collect::<Result<_, _>>()
        .map_err(integrity)?;
    // Balances after each posting: from each wallet's balance now,
    // walking back over the later postings.
    let mut running: HashMap<i64, i64> = HashMap::new();
    let mut after_each = vec![0i64; rows.len()];
    for (i, r) in rows.iter().enumerate().rev() {
        let now = *running.entry(r.4).or_insert(r.10);
        after_each[i] = now;
        running.insert(r.4, now - r.3);
    }
    rows.into_iter()
        .zip(after_each)
        .map(
            |(
                (
                    seq,
                    ledger,
                    reason,
                    amount,
                    _,
                    owner,
                    character,
                    group,
                    account,
                    kind,
                    _,
                    other,
                    actor,
                ),
                balance,
            )| {
                let holder = match (owner.as_str(), character, group, account) {
                    ("character", Some(c), _, _) => {
                        Holder::Character(CharacterId::parse(&c).map_err(|_| bad("character"))?)
                    }
                    ("group", _, Some(g), _) => {
                        Holder::Group(GroupId::parse(&g).map_err(|_| bad("group"))?)
                    }
                    ("account", _, _, Some(a)) => {
                        Holder::Account(JointAccountId::parse(&a).map_err(|_| bad("account"))?)
                    }
                    _ => return Err(bad("wallet owner")),
                };
                Ok(MoneyChange {
                    ledger,
                    sequence: u64::try_from(seq).map_err(|_| bad("sequence"))?,
                    holder,
                    kind: kind
                        .as_deref()
                        .and_then(|k| AccountKind::parse(k).ok())
                        .ok_or_else(|| bad("kind"))?,
                    delta: amount,
                    balance,
                    reason,
                    counterparty: other
                        .as_deref()
                        .and_then(counterparty)
                        .ok_or_else(|| bad("counterparty"))?,
                    actor: actor
                        .map(|a| CharacterId::parse(&a).map_err(|_| bad("actor")))
                        .transpose()?,
                })
            },
        )
        .collect()
}
