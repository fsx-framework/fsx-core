// SPDX-License-Identifier: GPL-3.0-only
//! Independent invariant checks over a whole world (the `reconcile` command):
//! ledger and receipt checks here, with the group journal, shop sale and
//! inventory stock checks of their modules. Read-only: every check runs in
//! one read transaction, so the report describes a single snapshot. Each
//! check is a query for offending rows, never the executor's own code path.

use crate::StorageError;
use crate::economy::Settings;
use rusqlite::Connection;
use serde_json::{Map, Value, json};

/// Offending rows reported per failed check.
const EXAMPLES: usize = 8;

/// `(name, query)`: each query returns one TEXT column per offending row.
/// `?1` is the configured currency (or NULL) and `?2` the clearing floor.
const CHECKS: &[(&str, &str)] = &[
    (
        "walletsMatchPostings",
        "SELECT CAST(w.wallet_id AS TEXT) FROM wallets w LEFT JOIN \
         (SELECT wallet_id, sum(amount) AS total FROM ledger_entries GROUP BY wallet_id) e \
         ON e.wallet_id = w.wallet_id WHERE w.balance <> coalesce(e.total, 0) ORDER BY w.wallet_id",
    ),
    (
        "transactionsBalance",
        "SELECT t.ledger_id FROM ledger_transactions t \
         LEFT JOIN ledger_entries e ON e.ledger_id = t.ledger_id GROUP BY t.ledger_id \
         HAVING count(e.ledger_id) < 2 OR coalesce(sum(e.amount), 0) <> 0 ORDER BY t.sequence",
    ),
    (
        "postingsInTransactionCurrency",
        "SELECT e.ledger_id || ':' || e.line FROM ledger_entries e \
         JOIN ledger_transactions t ON t.ledger_id = e.ledger_id \
         JOIN wallets w ON w.wallet_id = e.wallet_id WHERE w.currency <> t.currency",
    ),
    (
        "currenciesSumToZero",
        "SELECT currency FROM wallets GROUP BY currency HAVING sum(balance) <> 0",
    ),
    (
        "noOrphanPostings",
        "SELECT e.ledger_id || ':' || e.line FROM ledger_entries e \
         LEFT JOIN ledger_transactions t ON t.ledger_id = e.ledger_id \
         LEFT JOIN wallets w ON w.wallet_id = e.wallet_id \
         WHERE t.ledger_id IS NULL OR w.wallet_id IS NULL",
    ),
    (
        "balancesInRange",
        // Character and group wallets may go down to their kind's floor,
        // checked by `walletsWithinTheirKindFloor`.
        "SELECT CAST(wallet_id AS TEXT) FROM wallets WHERE \
         (owner_kind = 'merchant' AND (balance < 0 OR balance > 9000000000000)) \
         OR (owner_kind IN ('character', 'group') \
           AND (balance < -9000000000000 OR balance > 9000000000000)) \
         OR (owner_kind = 'sink' AND balance < 0) \
         OR (owner_kind = 'account' AND (balance < 0 OR balance > 9000000000000)) \
         OR (owner_kind = 'clearing' AND (balance > 0 OR balance < ?2))",
    ),
    (
        "walletsInConfiguredCurrency",
        "SELECT CAST(wallet_id AS TEXT) FROM wallets WHERE ?1 IS NOT NULL AND currency <> ?1",
    ),
    (
        // Issuance: openings, `money.pay`, `money.payAny` and payroll.
        "clearingOnlyInIssuance",
        "SELECT e.ledger_id FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
         JOIN ledger_transactions t ON t.ledger_id = e.ledger_id \
         LEFT JOIN operation_receipts r ON r.key_id = t.key_id \
         WHERE w.owner_kind = 'clearing' AND t.code <> 'opening' AND t.code <> 'payroll' \
         AND r.command IS NOT 'money.pay' AND r.command IS NOT 'money.payAny'",
    ),
    (
        "committedTransfersMatchTheirLedger",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         JOIN operation_keys k ON k.key_id = r.key_id \
         LEFT JOIN ledger_transactions t ON t.key_id = r.key_id \
         WHERE r.command = 'money.transfer' AND r.status = 'committed' AND ( \
           t.ledger_id IS NULL OR t.code <> 'transfer' OR t.sequence <> r.sequence \
           OR k.actor_kind <> 'character' \
           OR (SELECT count(*) FROM ledger_entries e WHERE e.ledger_id = t.ledger_id) <> 2 \
           OR NOT EXISTS (SELECT 1 FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
             WHERE e.ledger_id = t.ledger_id AND w.character_id = k.actor_id AND e.amount < 0) \
           OR NOT EXISTS (SELECT 1 FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
             WHERE e.ledger_id = t.ledger_id AND w.owner_kind = 'character' \
             AND w.character_id <> k.actor_id AND e.amount > 0) \
           OR (r.pruned_at IS NULL AND ( \
             t.ledger_id IS NOT json_extract(r.result, '$.ledgerId') \
             OR t.currency IS NOT json_extract(r.result, '$.currency') \
             OR json_extract(r.result, '$.amount') IS NOT json_extract(r.intent, '$[3]') \
             OR NOT EXISTS (SELECT 1 FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
               WHERE e.ledger_id = t.ledger_id AND w.character_id = k.actor_id \
               AND e.amount = -CAST(json_extract(r.intent, '$[3]') AS INTEGER)) \
             OR NOT EXISTS (SELECT 1 FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
               WHERE e.ledger_id = t.ledger_id AND w.character_id = json_extract(r.intent, '$[2]') \
               AND e.amount = CAST(json_extract(r.intent, '$[3]') AS INTEGER))))) \
         ORDER BY r.sequence",
    ),
    (
        "uncommittedHaveNoLedger",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         JOIN ledger_transactions t ON t.key_id = r.key_id WHERE r.status <> 'committed'",
    ),
    (
        "noOrphanTransactions",
        "SELECT t.ledger_id FROM ledger_transactions t \
         LEFT JOIN operation_receipts r ON r.key_id = t.key_id \
         WHERE (t.code = 'transfer' AND (r.key_id IS NULL OR r.status <> 'committed' \
             OR r.command NOT IN ('money.transfer', 'shop.purchase', 'money.move', 'money.pay', \
               'money.charge', 'money.groupMove', 'invoice.pay', 'accounts.deposit', \
               'accounts.withdraw', 'accounts.transfer', 'money.payAny', 'money.chargeAny') \
             OR (r.command = 'shop.purchase' \
               AND NOT EXISTS (SELECT 1 FROM sales s WHERE s.ledger_id = t.ledger_id)))) \
         OR (t.code = 'opening' AND (NOT EXISTS (SELECT 1 FROM audit_events a \
             WHERE a.action IN ('money.opening', 'character.starter') AND a.subject = t.ledger_id) \
           OR (SELECT count(*) FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
             WHERE e.ledger_id = t.ledger_id AND ((w.owner_kind = 'clearing' AND e.amount < 0) \
             OR (w.owner_kind IN ('character', 'merchant') AND e.amount > 0))) <> 2)) \
         OR (t.code = 'payroll' AND (r.key_id IS NULL OR r.status <> 'committed' \
             OR r.command <> 'money.payroll')) \
         ORDER BY t.sequence",
    ),
    (
        "oneAuditPerReceipt",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         WHERE (SELECT count(*) FROM audit_events a WHERE a.sequence = r.sequence) <> 1",
    ),
    (
        "sequencesAreUnique",
        "SELECT CAST(sequence AS TEXT) FROM ledger_transactions \
         WHERE code IN ('opening', 'payroll') \
         AND sequence IN (SELECT sequence FROM operation_receipts)",
    ),
    (
        "sequenceIsLatest",
        "SELECT CAST(last_sequence AS TEXT) FROM world WHERE last_sequence <> max( \
         coalesce((SELECT max(sequence) FROM operation_receipts), 0), \
         coalesce((SELECT max(sequence) FROM ledger_transactions), 0))",
    ),
    (
        "oneOpenEra",
        "SELECT CAST(count(*) AS TEXT) FROM operation_eras WHERE state = 'open' HAVING count(*) <> 1",
    ),
    (
        // Pruned: bodies go only with their era, links stay.
        "receiptsPrunedOnlyWithTheirEra",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         JOIN operation_eras e ON e.era_id = r.era_id \
         WHERE (e.state = 'pruned') <> (r.pruned_at IS NOT NULL) \
           OR r.pruned_at IS NOT e.pruned_at \
           OR (r.pruned_at IS NOT NULL AND (r.intent IS NOT NULL OR r.result IS NOT NULL)) \
         ORDER BY r.sequence",
    ),
    (
        "prunedErasAudited",
        "SELECT e.era_id FROM operation_eras e WHERE e.state = 'pruned' AND (SELECT count(*) \
         FROM audit_events a WHERE a.action = 'era.pruned' \
           AND json_extract(a.subject, '$.era') = e.era_id) <> 1",
    ),
];

fn failed(context: &str, e: rusqlite::Error) -> StorageError {
    StorageError::failed(&format!("reconcile {context}"), e)
}

/// Which per-character records the enabled modules require.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Required {
    /// The inventory module: one bag per active character.
    pub bags: bool,
    /// The status module: each configured status per active character.
    pub statuses: bool,
}

/// Run every check and return the machine-readable report. `passed` is
/// true only if every check found nothing. Stock, movement and version
/// checks always run, across bags and merchant stock; `bags_required`
/// (the inventory module is enabled) adds one bag per active character.
pub fn reconcile(
    conn: &Connection,
    economy: Option<&Settings>,
    bags_required: bool,
) -> Result<Value, StorageError> {
    reconcile_with(
        conn,
        economy,
        Required {
            bags: bags_required,
            statuses: false,
        },
    )
}

/// [`reconcile`] with the per-character records each enabled module
/// requires. Status and item-use checks always run.
pub fn reconcile_with(
    conn: &Connection,
    economy: Option<&Settings>,
    required: Required,
) -> Result<Value, StorageError> {
    let bags_required = required.bags;
    // A read transaction: one consistent snapshot for every query.
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| failed("begin", e))?;
    let currency = economy.map(|s| s.currency.as_str().to_owned());
    let floor = economy.map_or(i64::MIN, |s| s.floor.get());
    let mut checks = Map::new();
    let mut passed = true;
    let mut add = |name: &str, offending: Vec<String>, checks: &mut Map<String, Value>| {
        let ok = offending.is_empty();
        passed &= ok;
        let examples: Vec<&String> = offending.iter().take(EXAMPLES).collect();
        checks.insert(
            name.into(),
            json!({"pass": ok, "failures": offending.len(), "examples": examples}),
        );
    };
    let integrity: Vec<String> = tx
        .prepare("PRAGMA integrity_check")
        .and_then(|mut s| s.query_map([], |r| r.get(0))?.collect())
        .map_err(|e| failed("integrity", e))?;
    let integrity = integrity.into_iter().filter(|m| m != "ok").collect();
    add("integrity", integrity, &mut checks);
    let dangling: Vec<String> = tx
        .prepare("PRAGMA foreign_key_check")
        .and_then(|mut s| {
            s.query_map([], |r| {
                Ok(format!(
                    "{}->{}",
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(2)?
                ))
            })?
            .collect()
        })
        .map_err(|e| failed("foreign keys", e))?;
    add("foreignKeys", dangling, &mut checks);
    let bound: [&dyn rusqlite::ToSql; 2] = [&currency, &floor];
    let all = CHECKS
        .iter()
        .chain(crate::group_reconcile::CHECKS)
        .chain(crate::shop::reconcile::CHECKS)
        .chain(crate::inventory::reconcile::checks(bags_required))
        .chain(crate::status::reconcile::checks(required.statuses))
        .chain(crate::identity_ext::reconcile::CHECKS)
        .chain(crate::world_data::CHECKS)
        .chain(crate::identity_admin::reconcile::CHECKS)
        .chain(crate::vehicles::CHECKS)
        .chain(crate::money::reconcile::CHECKS)
        .chain(crate::inventory::capacity::CHECKS)
        .chain(crate::inventory::container_items::CHECKS)
        .chain(crate::inventory::runtime::CHECKS)
        .chain(crate::money::joint::CHECKS)
        .chain(crate::money::pause::CHECKS);
    let floors = crate::money::reconcile::floor_check(economy);
    let floors = floors.as_ref().map(|(name, sql)| (*name, sql.as_str()));
    for (name, sql) in all.map(|(n, q)| (*n, *q)).chain(floors) {
        let rows: Vec<String> = tx
            .prepare(sql)
            .and_then(|mut s| {
                // Bind only the parameters this query names (?1, then ?2).
                let n = s.parameter_count().min(bound.len());
                s.query_map(&bound[..n], |r| r.get(0))?.collect()
            })
            .map_err(|e| failed(name, e))?;
        add(name, rows, &mut checks);
    }
    let totals = totals(&tx)?;
    Ok(json!({"passed": passed, "checks": checks, "totals": totals}))
}

fn totals(conn: &Connection) -> Result<Value, StorageError> {
    let count = |sql: &str| -> Result<i64, StorageError> {
        conn.query_row(sql, [], |r| r.get(0))
            .map_err(|e| failed("totals", e))
    };
    let status = |s: &str| -> Result<i64, StorageError> {
        conn.query_row(
            "SELECT count(*) FROM operation_receipts WHERE status = ?1",
            [s],
            |r| r.get(0),
        )
        .map_err(|e| failed("totals", e))
    };
    let currencies: Map<String, Value> = conn
        .prepare(
            "SELECT currency, \
             CAST(coalesce(sum(CASE WHEN owner_kind = 'clearing' THEN balance END), 0) AS TEXT), \
             CAST(coalesce(sum(CASE WHEN owner_kind <> 'clearing' THEN balance END), 0) AS TEXT) \
             FROM wallets GROUP BY currency ORDER BY currency",
        )
        .and_then(|mut s| {
            s.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    json!({"clearing": r.get::<_, String>(1)?, "held": r.get::<_, String>(2)?}),
                ))
            })?
            .collect()
        })
        .map_err(|e| failed("totals", e))?;
    Ok(json!({
        "wallets": count("SELECT count(*) FROM wallets")?,
        "ledgerTransactions": count("SELECT count(*) FROM ledger_transactions")?,
        "postings": count("SELECT count(*) FROM ledger_entries")?,
        "receipts": {
            "committed": status("committed")?,
            "declined": status("declined")?,
            "cancelled": status("cancelled")?,
            "pruned": count("SELECT count(*) FROM operation_receipts WHERE pruned_at IS NOT NULL")?,
        },
        "lastSequence": count("SELECT last_sequence FROM world WHERE singleton = 1")?.to_string(),
        "currencies": currencies,
        "shop": crate::shop::reconcile::TOTALS
            .iter()
            .map(|(name, sql)| Ok(((*name).to_owned(), json!(count(sql)?))))
            .collect::<Result<Map<String, Value>, StorageError>>()?,
        "inventory": crate::inventory::reconcile::TOTALS
            .iter()
            .map(|(name, sql)| Ok(((*name).to_owned(), json!(count(sql)?))))
            .collect::<Result<Map<String, Value>, StorageError>>()?,
        "status": crate::status::reconcile::TOTALS
            .iter()
            .map(|(name, sql)| Ok(((*name).to_owned(), json!(count(sql)?))))
            .collect::<Result<Map<String, Value>, StorageError>>()?,
        "vehicles": crate::vehicles::TOTALS
            .iter()
            .map(|(name, sql)| Ok(((*name).to_owned(), json!(count(sql)?))))
            .collect::<Result<Map<String, Value>, StorageError>>()?,
        "money": crate::money::reconcile::TOTALS
            .iter()
            .chain(crate::money::joint::TOTALS)
            .map(|(name, sql)| Ok(((*name).to_owned(), json!(count(sql)?))))
            .collect::<Result<Map<String, Value>, StorageError>>()?,
        "groups": crate::group_reconcile::TOTALS
            .iter()
            .map(|(name, sql)| Ok(((*name).to_owned(), json!(count(sql)?))))
            .collect::<Result<Map<String, Value>, StorageError>>()?,
        "identity": crate::identity_ext::reconcile::TOTALS
            .iter()
            .chain(crate::world_data::TOTALS)
            .chain(crate::identity_admin::reconcile::TOTALS)
            .map(|(name, sql)| Ok(((*name).to_owned(), json!(count(sql)?))))
            .collect::<Result<Map<String, Value>, StorageError>>()?,
    }))
}
