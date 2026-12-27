// SPDX-License-Identifier: GPL-3.0-only
//! Reconcile checks of account kinds, budgeted pay, charges, group
//! accounts, payroll and invoices. Each is a query for offending rows,
//! independent of the executor's code. `?1` is the configured currency, or
//! NULL without the economy module.

use crate::economy::Settings;

/// `(name, query)`, each returning one TEXT column per offending row.
pub const CHECKS: &[(&str, &str)] = &[
    (
        "walletsHaveKinds",
        // Once the first sync recorded the default kind, every wallet has
        // one; a world migrated but not yet synced is pending, not wrong.
        "SELECT CAST(wallet_id AS TEXT) FROM wallets WHERE EXISTS (SELECT 1 FROM economy_world) \
         AND owner_kind IN ('character', 'group') AND kind IS NULL ORDER BY wallet_id",
    ),
    (
        "groupWalletsInTheDefaultKind",
        "SELECT CAST(w.wallet_id AS TEXT) FROM wallets w JOIN economy_world d \
         WHERE w.owner_kind = 'group' AND w.kind IS NOT d.default_kind ORDER BY w.wallet_id",
    ),
    (
        "transfersWithinOneKind",
        "SELECT t.ledger_id FROM ledger_transactions t \
         JOIN operation_receipts r ON r.key_id = t.key_id \
         WHERE r.command = 'money.transfer' AND (SELECT count(DISTINCT coalesce(w.kind, '')) \
           FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
           WHERE e.ledger_id = t.ledger_id) <> 1 \
         OR (r.command = 'money.transfer' AND r.pruned_at IS NULL \
           AND json_extract(r.intent, '$[5]') IS NOT NULL AND EXISTS (SELECT 1 \
             FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
             WHERE e.ledger_id = t.ledger_id AND w.kind IS NOT json_extract(r.intent, '$[5]'))) \
         ORDER BY t.sequence",
    ),
    (
        "committedMoneyCallsMatchTheirLedger",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         LEFT JOIN ledger_transactions t ON t.key_id = r.key_id \
         WHERE r.status = 'committed' AND r.command IN ('money.move', 'money.pay', \
           'money.charge', 'money.groupMove', 'invoice.pay', 'money.payAny', \
           'money.chargeAny') AND ( \
           t.ledger_id IS NULL OR t.code <> 'transfer' OR t.sequence <> r.sequence \
           OR (SELECT count(*) FROM ledger_entries e WHERE e.ledger_id = t.ledger_id) <> 2 \
           OR (r.pruned_at IS NULL AND ( \
             t.ledger_id IS NOT json_extract(r.result, '$.ledgerId') \
             OR t.currency IS NOT json_extract(r.result, '$.currency') \
             OR NOT EXISTS (SELECT 1 FROM ledger_entries e WHERE e.ledger_id = t.ledger_id \
               AND e.amount = CAST(json_extract(r.result, '$.amount') AS INTEGER))))) \
         ORDER BY r.sequence",
    ),
    (
        "movesStayWithTheActor",
        "SELECT t.ledger_id FROM ledger_transactions t \
         JOIN operation_receipts r ON r.key_id = t.key_id \
         JOIN operation_keys k ON k.key_id = r.key_id WHERE r.command = 'money.move' \
         AND EXISTS (SELECT 1 FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
           WHERE e.ledger_id = t.ledger_id AND (w.owner_kind <> 'character' \
             OR w.character_id IS NOT k.actor_id)) ORDER BY t.sequence",
    ),
    (
        // Every payment to a character has one row; a `money.payAny` into a
        // group account has none.
        "paymentsMatchTheirLedger",
        "SELECT p.ledger_id FROM money_payments p \
         LEFT JOIN ledger_transactions t ON t.ledger_id = p.ledger_id \
         LEFT JOIN operation_receipts r ON r.key_id = p.key_id \
         WHERE t.ledger_id IS NULL OR t.key_id IS NOT p.key_id \
           OR coalesce(r.command, '') NOT IN ('money.pay', 'money.payAny') \
           OR r.status IS NOT 'committed' \
           OR NOT EXISTS (SELECT 1 FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
             WHERE e.ledger_id = p.ledger_id AND w.owner_kind = 'clearing' AND e.amount = -p.amount) \
           OR NOT EXISTS (SELECT 1 FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
             WHERE e.ledger_id = p.ledger_id AND w.owner_kind = 'character' \
             AND w.character_id = p.character_id AND w.kind = p.kind AND e.amount = p.amount) \
         UNION ALL SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         WHERE r.command IN ('money.pay', 'money.payAny') AND r.status = 'committed' \
           AND (SELECT count(*) FROM money_payments p WHERE p.key_id = r.key_id) <> \
             (SELECT count(*) FROM ledger_transactions t \
              JOIN ledger_entries e ON e.ledger_id = t.ledger_id \
              JOIN wallets w ON w.wallet_id = e.wallet_id \
              WHERE t.key_id = r.key_id AND w.owner_kind = 'character' AND e.amount > 0)",
    ),
    (
        // `money.payAny` and `money.chargeAny` run in their
        // resource's scope and move the intent's amount and kind between
        // its holder and issuance, the sink or `toGroup`.
        "resourceMoneyCallsMatchTheirIntents",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         JOIN operation_keys k ON k.key_id = r.key_id \
         LEFT JOIN ledger_transactions t ON t.key_id = r.key_id \
         WHERE r.command IN ('money.payAny', 'money.chargeAny') AND ( \
           k.actor_id IS NOT ('resource:' || k.resource) \
           OR (r.status = 'committed' AND (SELECT count(*) FROM ledger_entries e \
             JOIN wallets w ON w.wallet_id = e.wallet_id WHERE e.ledger_id = t.ledger_id \
             AND ((r.command = 'money.payAny' AND ((e.amount < 0 AND w.owner_kind = 'clearing') \
                 OR (e.amount > 0 AND w.owner_kind IN ('character', 'group')))) \
               OR (r.command = 'money.chargeAny' \
                 AND ((e.amount < 0 AND w.owner_kind IN ('character', 'group')) \
                   OR (e.amount > 0 AND w.owner_kind IN ('group', 'sink')))))) <> 2) \
           OR (r.status = 'committed' AND r.pruned_at IS NULL AND ( \
             t.reason IS NOT json_extract(r.intent, '$[6]') \
             OR NOT EXISTS (SELECT 1 FROM ledger_entries e JOIN wallets w \
               ON w.wallet_id = e.wallet_id WHERE e.ledger_id = t.ledger_id \
               AND w.owner_kind = json_extract(r.intent, '$[2]') \
               AND coalesce(w.character_id, w.group_id) = json_extract(r.intent, '$[3]') \
               AND w.kind = json_extract(r.intent, '$[4]') \
               AND e.amount = CAST(json_extract(r.intent, '$[5]') AS INTEGER) \
                 * (CASE r.command WHEN 'money.payAny' THEN 1 ELSE -1 END)) \
             OR (r.command = 'money.chargeAny' AND NOT EXISTS (SELECT 1 FROM ledger_entries e \
               JOIN wallets w ON w.wallet_id = e.wallet_id WHERE e.ledger_id = t.ledger_id \
               AND e.amount > 0 AND w.group_id IS json_extract(r.intent, '$[7]')))))) \
         ORDER BY r.sequence",
    ),
    (
        "chargesPayAGroupOrTheSink",
        "SELECT t.ledger_id FROM ledger_transactions t \
         JOIN operation_receipts r ON r.key_id = t.key_id \
         WHERE r.command IN ('money.charge', 'money.chargeAny') AND NOT EXISTS (SELECT 1 FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
           WHERE e.ledger_id = t.ledger_id AND e.amount > 0 AND w.owner_kind IN ('group', 'sink')) \
         ORDER BY t.sequence",
    ),
    (
        "sinkOnlyInCharges",
        // Charges, and payments of resource invoices without a group.
        "SELECT e.ledger_id || ':' || e.line FROM ledger_entries e \
         JOIN wallets w ON w.wallet_id = e.wallet_id \
         JOIN ledger_transactions t ON t.ledger_id = e.ledger_id \
         LEFT JOIN operation_receipts r ON r.key_id = t.key_id \
         WHERE w.owner_kind = 'sink' AND (e.amount < 0 OR (r.command IS NOT 'money.charge' \
           AND r.command IS NOT 'money.chargeAny' \
           AND NOT (r.command = 'invoice.pay' AND EXISTS (SELECT 1 FROM invoices i \
             WHERE i.ledger_id = t.ledger_id AND i.issuer IS NOT NULL AND i.group_id IS NULL))))",
    ),
    (
        "payrollRunsHaveTheirReceipt",
        "SELECT CAST(p.interval_start AS TEXT) FROM payroll_runs p \
         LEFT JOIN operation_receipts r ON r.key_id = p.key_id \
         LEFT JOIN operation_keys k ON k.key_id = p.key_id \
         WHERE r.command IS NOT 'money.payroll' OR r.status IS NOT 'committed' \
           OR k.actor_id IS NOT ('payroll:' || p.interval_start) \
         UNION ALL SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         WHERE r.command = 'money.payroll' \
           AND NOT EXISTS (SELECT 1 FROM payroll_runs p WHERE p.key_id = r.key_id)",
    ),
    (
        "payrollPaymentsMatchTheirLedger",
        "SELECT p.ledger_id FROM payroll_payments p JOIN payroll_runs run \
           ON run.interval_start = p.interval_start \
         LEFT JOIN ledger_transactions t ON t.ledger_id = p.ledger_id \
         WHERE t.ledger_id IS NULL OR t.code <> 'payroll' OR t.key_id IS NOT run.key_id \
           OR (SELECT count(*) FROM ledger_entries e WHERE e.ledger_id = t.ledger_id) <> 2 \
           OR NOT EXISTS (SELECT 1 FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
             WHERE e.ledger_id = p.ledger_id AND w.owner_kind = 'character' \
             AND w.character_id = p.character_id AND e.amount = p.amount \
             AND w.kind IS (SELECT default_kind FROM economy_world)) \
           OR NOT EXISTS (SELECT 1 FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
             WHERE e.ledger_id = p.ledger_id AND e.amount = -p.amount \
             AND ((run.source = 'issuance' AND w.owner_kind = 'clearing') \
               OR (run.source = 'group' AND w.owner_kind = 'group' AND w.group_id = p.group_id))) \
         UNION ALL SELECT t.ledger_id FROM ledger_transactions t WHERE t.code = 'payroll' \
           AND NOT EXISTS (SELECT 1 FROM payroll_payments p WHERE p.ledger_id = t.ledger_id)",
    ),
    (
        "invoicesMatchTheirReceipts",
        // A character's invoice under its sender's keys; a resource's under
        // `resource:<issuer>`, cancelled only by it.
        "SELECT i.invoice_id FROM invoices i \
         LEFT JOIN operation_receipts c ON c.key_id = i.key_id \
         LEFT JOIN operation_receipts x ON x.key_id = i.closed_key_id \
         LEFT JOIN operation_keys ck ON ck.key_id = i.key_id \
         LEFT JOIN operation_keys xk ON xk.key_id = i.closed_key_id \
         WHERE c.command IS NOT (CASE WHEN i.issuer IS NULL THEN 'invoice.create' \
             ELSE 'invoice.createAny' END) \
           OR c.status IS NOT 'committed' OR c.sequence IS NOT i.sequence \
           OR ck.actor_id IS NOT coalesce(i.sender_id, 'resource:' || i.issuer) \
           OR (i.status = 'paid' AND (x.command IS NOT 'invoice.pay' \
             OR x.status IS NOT 'committed' OR xk.actor_id IS NOT i.recipient_id)) \
           OR (i.status = 'cancelled' AND (x.status IS NOT 'committed' \
             OR x.command IS NOT (CASE WHEN i.issuer IS NULL THEN 'invoice.cancel' \
               ELSE 'invoice.cancelAny' END) \
             OR xk.actor_id IS NOT coalesce(i.sender_id, 'resource:' || i.issuer))) \
         UNION ALL SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         WHERE r.status = 'committed' AND ((r.command IN ('invoice.create', 'invoice.createAny') \
             AND NOT EXISTS (SELECT 1 FROM invoices i WHERE i.key_id = r.key_id)) \
           OR (r.command IN ('invoice.pay', 'invoice.cancel', 'invoice.cancelAny') \
             AND NOT EXISTS (SELECT 1 FROM invoices i WHERE i.closed_key_id = r.key_id)))",
    ),
    (
        "paidInvoicesMatchTheirLedger",
        "SELECT i.invoice_id FROM invoices i \
         LEFT JOIN ledger_transactions t ON t.ledger_id = i.ledger_id \
         WHERE i.status = 'paid' AND (t.ledger_id IS NULL OR t.key_id IS NOT i.closed_key_id \
           OR t.currency IS NOT i.currency \
           OR NOT EXISTS (SELECT 1 FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
             WHERE e.ledger_id = t.ledger_id AND w.owner_kind = 'character' \
             AND w.character_id = i.recipient_id AND e.amount = -i.amount) \
           OR NOT EXISTS (SELECT 1 FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
             WHERE e.ledger_id = t.ledger_id AND e.amount = i.amount AND ( \
               (i.group_id IS NULL AND i.issuer IS NULL AND w.owner_kind = 'character' \
                 AND w.character_id = i.sender_id) \
               OR (i.group_id IS NULL AND i.issuer IS NOT NULL AND w.owner_kind = 'sink') \
               OR (i.group_id IS NOT NULL AND w.owner_kind = 'group' \
                 AND w.group_id = i.group_id)))) \
         ORDER BY i.sequence",
    ),
    (
        "openInvoicesBounded",
        "SELECT recipient_id FROM invoices WHERE status = 'open' GROUP BY recipient_id \
         HAVING count(*) > 50",
    ),
];

/// Every character and group wallet within its kind's configured floor:
/// built from the configuration (kind IDs are validated tokens). A kind
/// no longer configured, and every group wallet, has the floor 0.
pub fn floor_check(economy: Option<&Settings>) -> Option<(&'static str, String)> {
    let settings = economy?;
    let floors: Vec<String> = settings
        .money
        .kinds
        .iter()
        .map(|d| format!("('{}', {})", d.id.as_str(), d.floor))
        .collect();
    Some((
        "walletsWithinTheirKindFloor",
        format!(
            "WITH floors (kind, floor) AS (VALUES {}) \
             SELECT CAST(w.wallet_id AS TEXT) FROM wallets w \
             LEFT JOIN floors f ON f.kind = w.kind \
             WHERE (w.owner_kind = 'character' AND w.balance < coalesce(f.floor, 0)) \
             OR (w.owner_kind = 'group' AND w.balance < 0) ORDER BY w.wallet_id",
            floors.join(", ")
        ),
    ))
}

/// Report totals.
pub const TOTALS: &[(&str, &str)] = &[
    ("payments", "SELECT count(*) FROM money_payments"),
    ("payrollRuns", "SELECT count(*) FROM payroll_runs"),
    ("payrollPayments", "SELECT count(*) FROM payroll_payments"),
    (
        "openInvoices",
        "SELECT count(*) FROM invoices WHERE status = 'open'",
    ),
    (
        "paidInvoices",
        "SELECT count(*) FROM invoices WHERE status = 'paid'",
    ),
    (
        "cancelledInvoices",
        "SELECT count(*) FROM invoices WHERE status = 'cancelled'",
    ),
    (
        "resourceInvoices",
        "SELECT count(*) FROM invoices WHERE issuer IS NOT NULL",
    ),
    (
        "groupWallets",
        "SELECT count(*) FROM wallets WHERE owner_kind = 'group'",
    ),
];
