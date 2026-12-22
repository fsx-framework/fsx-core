// SPDX-License-Identifier: GPL-3.0-only
//! Independent status and item-use checks over the whole world. Read-only.
//! Each check is one SQL query that must hold; a failure names the broken
//! invariant and never repairs anything. `fsx-server reconcile` folds them
//! into its one report, in the same snapshot as the ledger, stock and receipt
//! checks.
//!
//! Stock conservation itself is the inventory module's: an item use is a
//! removal with no destination, which the per-container and per-item
//! checks already count. These checks tie each removal to its use.

/// Named invariants: each query returns one TEXT column per offending row.
pub(crate) const CHECKS: &[(&str, &str)] = &[
    (
        // Every stored value lies within its definition's bounds.
        "statusValuesWithinBounds",
        "SELECT v.character_id || ':' || v.status_id FROM character_status v \
         JOIN status_definitions d ON d.status_id = v.status_id \
         WHERE v.value_milli < 0 OR v.value_milli > d.max_points * 1000 \
         ORDER BY v.character_id, v.status_id",
    ),
    (
        "statusDefinitionsMatchTheirHistory",
        "SELECT d.status_id FROM status_definitions d \
         LEFT JOIN status_definition_versions v ON v.status_id = d.status_id \
           AND v.version = d.version \
         WHERE v.status_id IS NULL OR v.label IS NOT d.label OR v.max_points IS NOT d.max_points \
           OR v.start_points IS NOT d.start_points OR v.decay_per_hour IS NOT d.decay_per_hour \
           OR (SELECT max(version) FROM status_definition_versions x \
               WHERE x.status_id = d.status_id) <> d.version \
         ORDER BY d.status_id",
    ),
    (
        // A value changes only under the actor's own committed operation.
        "statusChangesHaveCommittedReceipts",
        "SELECT CAST(c.change_id AS TEXT) FROM status_changes c \
         LEFT JOIN operation_receipts r ON r.key_id = c.key_id \
         LEFT JOIN operation_keys k ON k.key_id = c.key_id \
         WHERE r.status IS NOT 'committed' \
           OR r.command NOT IN ('status.adjust', 'inventory.use') \
           OR k.actor_kind IS NOT 'character' OR k.actor_id IS NOT c.character_id \
         ORDER BY c.change_id",
    ),
    (
        // Each change is its delta, clamped to 0 and the maximum of the
        // definition version it was made under.
        "statusChangesAreClamped",
        "SELECT CAST(c.change_id AS TEXT) FROM status_changes c \
         LEFT JOIN status_definition_versions v ON v.status_id = c.status_id \
           AND v.version = c.definition_version \
         WHERE v.status_id IS NULL OR c.before_milli > v.max_points * 1000 \
           OR c.after_milli <> max(0, min(v.max_points * 1000, c.before_milli + c.delta_milli)) \
         ORDER BY c.change_id",
    ),
    (
        // An adjustment changes exactly its one status by its input; an
        // item use changes exactly the statuses its result reports.
        "statusReceiptsMatchTheirChanges",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         WHERE r.status = 'committed' AND ( \
           (r.command = 'status.adjust' AND ( \
             (SELECT count(*) FROM status_changes c WHERE c.key_id = r.key_id) <> 1 \
             OR (r.pruned_at IS NULL AND NOT EXISTS (SELECT 1 FROM status_changes c \
               WHERE c.key_id = r.key_id AND c.status_id = json_extract(r.intent, '$[2]') \
               AND c.delta_milli = json_extract(r.intent, '$[3]') \
               AND c.reason = json_extract(r.intent, '$[4]') \
               AND c.after_milli = json_extract(r.result, '$.value') \
               AND c.at_ms = CAST(json_extract(r.result, '$.asOf') AS INTEGER))))) \
           OR (r.command = 'inventory.use' AND ( \
             EXISTS (SELECT 1 FROM status_changes c \
               WHERE c.key_id = r.key_id AND c.reason <> 'item.used') \
             OR (r.pruned_at IS NULL AND ( \
               (SELECT count(*) FROM status_changes c WHERE c.key_id = r.key_id) \
                 <> (SELECT count(*) FROM json_each(r.result, '$.status')) \
               OR EXISTS (SELECT 1 FROM json_each(r.result, '$.status') j \
                 WHERE NOT EXISTS (SELECT 1 FROM status_changes c WHERE c.key_id = r.key_id \
                   AND c.status_id = j.key AND c.after_milli = j.value))))))) \
         ORDER BY r.sequence",
    ),
    (
        // A use removes `consumed` units of its item from the actor's own
        // bag in one movement without a destination, or moves nothing.
        "itemUsesMatchTheirMovements",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         JOIN operation_keys k ON k.key_id = r.key_id \
         WHERE r.status = 'committed' AND r.command = 'inventory.use' AND ( \
           (SELECT count(*) FROM stock_movements m WHERE m.key_id = r.key_id) > 1 \
           OR EXISTS (SELECT 1 FROM stock_movements m WHERE m.key_id = r.key_id AND ( \
             m.destination_id IS NOT NULL OR m.reason IS NOT 'item.used' \
             OR m.grant_key IS NOT NULL \
             OR m.source_id IS NOT (SELECT b.container_id FROM containers b \
               WHERE b.character_id = k.actor_id AND k.actor_kind = 'character') \
             OR (r.pruned_at IS NULL AND (m.item_id IS NOT json_extract(r.intent, '$[3]') \
               OR m.quantity IS NOT json_extract(r.result, '$.consumed'))))) \
           OR (r.pruned_at IS NULL AND (json_extract(r.result, '$.consumed') > 0) \
             <> EXISTS (SELECT 1 FROM stock_movements m WHERE m.key_id = r.key_id))) \
         ORDER BY r.sequence",
    ),
    (
        // Units leave the world as `item.used` only through an item use.
        "usedUnitsLeaveOnlyByUse",
        "SELECT CAST(m.movement_id AS TEXT) FROM stock_movements m \
         LEFT JOIN operation_receipts r ON r.key_id = m.key_id \
         WHERE m.reason = 'item.used' \
           AND (r.command IS NOT 'inventory.use' OR m.destination_id IS NOT NULL) \
         ORDER BY m.movement_id",
    ),
];

/// With the module enabled, every active character has each configured
/// status.
pub(crate) const VALUES: (&str, &str) = (
    "everyCharacterHasItsStatuses",
    "SELECT c.character_id || ':' || d.status_id FROM characters c \
     JOIN status_definitions d ON d.retired_at IS NULL \
     WHERE c.status = 'active' AND NOT EXISTS (SELECT 1 FROM character_status v \
       WHERE v.character_id = c.character_id AND v.status_id = d.status_id) \
     ORDER BY c.character_id, d.status_id",
);

/// Status totals for a reconcile report.
pub(crate) const TOTALS: &[(&str, &str)] = &[
    (
        "definitions",
        "SELECT count(*) FROM status_definitions WHERE retired_at IS NULL",
    ),
    (
        "retired",
        "SELECT count(*) FROM status_definitions WHERE retired_at IS NOT NULL",
    ),
    ("values", "SELECT count(*) FROM character_status"),
    ("changes", "SELECT count(*) FROM status_changes"),
    (
        "itemUses",
        "SELECT count(*) FROM operation_receipts \
         WHERE command = 'inventory.use' AND status = 'committed'",
    ),
];

/// The checks that apply: every status check, and the value check when the
/// module is enabled.
pub(crate) fn checks(
    values_required: bool,
) -> impl Iterator<Item = &'static (&'static str, &'static str)> {
    CHECKS.iter().chain(values_required.then_some(&VALUES))
}
