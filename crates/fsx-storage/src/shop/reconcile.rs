// SPDX-License-Identifier: GPL-3.0-only
//! Independent shop checks. Each is a query for offending rows, never the
//! checkout's own code path. `fsx-server reconcile` folds them into its
//! report beside the ledger checks; unit conservation across every container,
//! merchant stock included, is the inventory reconcile's `unitsConserved*`
//! checks.
//!
//! Every committed purchase has exactly one sale row, which links one
//! balanced two-posting ledger transaction (buyer debit, merchant credit,
//! keyed by the purchase), one movement from the merchant's stock to the
//! buyer's bag, the offer version it was bought at and the receipt. Every
//! other purchase outcome has none of these.

/// `(name, query)`: each query returns one TEXT column per offending row.
pub const CHECKS: &[(&str, &str)] = &[
    (
        "purchasesHaveOneSaleIfCommitted",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         WHERE r.command = 'shop.purchase' AND ( \
           (r.status = 'committed') <> EXISTS (SELECT 1 FROM sales s WHERE s.key_id = r.key_id) \
           OR (r.status <> 'committed' AND (EXISTS (SELECT 1 FROM stock_movements m \
             WHERE m.key_id = r.key_id) OR EXISTS (SELECT 1 FROM ledger_transactions t \
             WHERE t.key_id = r.key_id)))) \
         ORDER BY r.sequence",
    ),
    (
        "salesMatchTheirReceipts",
        "SELECT s.ledger_id FROM sales s \
         LEFT JOIN operation_receipts r ON r.key_id = s.key_id \
         LEFT JOIN operation_keys k ON k.key_id = s.key_id \
         WHERE r.key_id IS NULL OR r.status <> 'committed' OR r.command <> 'shop.purchase' \
           OR k.actor_kind <> 'character' OR k.actor_id <> s.buyer_id \
           OR (r.pruned_at IS NULL AND ( \
             json_extract(r.intent, '$[2]') IS NOT s.offer_id \
             OR json_extract(r.intent, '$[3]') IS NOT s.offer_version \
             OR json_extract(r.intent, '$[4]') IS NOT s.quantity \
             OR json_extract(r.result, '$.ledgerId') IS NOT s.ledger_id \
             OR json_extract(r.result, '$.offerId') IS NOT s.offer_id \
             OR json_extract(r.result, '$.offerVersion') IS NOT s.offer_version \
             OR json_extract(r.result, '$.quantity') IS NOT s.quantity \
             OR json_extract(r.result, '$.total') IS NOT CAST(s.total AS TEXT))) \
         ORDER BY s.ledger_id",
    ),
    (
        "salesMatchTheirOffer",
        "SELECT s.ledger_id FROM sales s \
         JOIN offers o ON o.offer_id = s.offer_id AND o.version = s.offer_version \
         JOIN operation_receipts r ON r.key_id = s.key_id \
         WHERE s.merchant_id <> o.merchant_id OR s.quantity > o.max_quantity \
           OR s.total <> s.quantity * o.unit_price \
           OR (r.pruned_at IS NULL AND (json_extract(r.result, '$.itemId') IS NOT o.item_id \
             OR json_extract(r.result, '$.currency') IS NOT o.currency)) \
         ORDER BY s.ledger_id",
    ),
    (
        "salesMatchTheirLedger",
        "SELECT s.ledger_id FROM sales s \
         JOIN ledger_transactions t ON t.ledger_id = s.ledger_id \
         JOIN operation_receipts r ON r.key_id = s.key_id \
         JOIN offers o ON o.offer_id = s.offer_id AND o.version = s.offer_version \
         WHERE t.code <> 'transfer' OR t.key_id IS NOT s.key_id OR t.reason <> 'sale' \
           OR t.sequence <> r.sequence OR t.currency <> o.currency \
           OR (SELECT count(*) FROM ledger_entries e WHERE e.ledger_id = t.ledger_id) <> 2 \
           OR NOT EXISTS (SELECT 1 FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
             WHERE e.ledger_id = t.ledger_id AND w.owner_kind = 'character' \
             AND w.character_id = s.buyer_id AND e.amount = -s.total) \
           OR NOT EXISTS (SELECT 1 FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
             WHERE e.ledger_id = t.ledger_id AND w.owner_kind = 'merchant' \
             AND w.merchant_id = s.merchant_id AND e.amount = s.total) \
         ORDER BY s.ledger_id",
    ),
    (
        "salesMatchTheirMovement",
        "SELECT s.ledger_id FROM sales s \
         JOIN offers o ON o.offer_id = s.offer_id AND o.version = s.offer_version \
         LEFT JOIN stock_movements m ON m.movement_id = s.movement_id \
         WHERE m.movement_id IS NULL OR m.key_id <> s.key_id OR m.item_id <> o.item_id \
           OR m.quantity <> s.quantity OR m.reason IS NOT NULL OR m.grant_key IS NOT NULL \
           OR m.source_id IS NOT (SELECT c.container_id FROM containers c \
                                  WHERE c.merchant_id = s.merchant_id) \
           OR m.destination_id IS NOT (SELECT c.container_id FROM containers c \
                                       WHERE c.kind = 'bag' AND c.character_id = s.buyer_id) \
           OR (SELECT count(*) FROM stock_movements x WHERE x.key_id = s.key_id) <> 1 \
         ORDER BY s.ledger_id",
    ),
    (
        "stockGrantsMatchTheirMovement",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         JOIN operation_keys k ON k.key_id = r.key_id \
         WHERE r.command = 'shop.stock' AND (r.status <> 'committed' \
           OR k.actor_kind <> 'account' OR k.resource <> 'fsx-operator' \
           OR (SELECT count(*) FROM stock_movements m WHERE m.key_id = r.key_id) <> 1 \
           OR NOT EXISTS (SELECT 1 FROM stock_movements m \
             JOIN containers c ON c.container_id = m.destination_id \
             WHERE m.key_id = r.key_id AND m.source_id IS NULL AND m.grant_key IS NOT NULL \
             AND k.actor_id = 'merchant:' || c.merchant_id \
             AND (r.pruned_at IS NOT NULL OR (c.merchant_id = json_extract(r.intent, '$[2]') \
               AND m.item_id = json_extract(r.intent, '$[3]') \
               AND m.quantity = json_extract(r.intent, '$[4]'))))) \
         ORDER BY r.sequence",
    ),
    (
        "merchantKeysOnlyStock",
        "SELECT CAST(k.key_id AS TEXT) FROM operation_keys k \
         LEFT JOIN operation_receipts r ON r.key_id = k.key_id \
         WHERE k.actor_id GLOB 'merchant:*' AND r.command IS NOT 'shop.stock'",
    ),
    (
        "merchantStockMovesOnlyBySalesAndGrants",
        "SELECT CAST(m.movement_id AS TEXT) FROM stock_movements m \
         WHERE EXISTS (SELECT 1 FROM containers c WHERE c.merchant_id IS NOT NULL \
             AND (c.container_id = m.source_id OR c.container_id = m.destination_id)) \
           AND NOT EXISTS (SELECT 1 FROM sales s WHERE s.movement_id = m.movement_id) \
           AND NOT EXISTS (SELECT 1 FROM operation_receipts r \
             WHERE r.key_id = m.key_id AND r.command = 'shop.stock') \
         ORDER BY m.movement_id",
    ),
    (
        "merchantWalletsMoveOnlyBySalesAndOpenings",
        "SELECT e.ledger_id || ':' || e.line FROM ledger_entries e \
         JOIN wallets w ON w.wallet_id = e.wallet_id \
         JOIN ledger_transactions t ON t.ledger_id = e.ledger_id \
         WHERE w.owner_kind = 'merchant' AND t.code <> 'opening' \
           AND NOT EXISTS (SELECT 1 FROM sales s WHERE s.ledger_id = t.ledger_id)",
    ),
    (
        "merchantsAreWhole",
        "SELECT m.merchant_id FROM merchants m \
         WHERE NOT EXISTS (SELECT 1 FROM containers c WHERE c.merchant_id = m.merchant_id) \
           OR NOT EXISTS (SELECT 1 FROM wallets w WHERE w.merchant_id = m.merchant_id)",
    ),
];

/// Shop totals for the reconcile report.
pub const TOTALS: &[(&str, &str)] = &[
    ("merchants", "SELECT count(*) FROM merchants"),
    ("offerVersions", "SELECT count(*) FROM offers"),
    ("activeOffers", "SELECT count(*) FROM active_offers"),
    ("sales", "SELECT count(*) FROM sales"),
];
