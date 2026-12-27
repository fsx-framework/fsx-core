// SPDX-License-Identifier: GPL-3.0-only
//! Independent inventory checks over the whole world. Read-only. Each check
//! is one SQL query that must hold; a failure names the broken invariant and
//! never repairs anything.
//!
//! `fsx-server reconcile` folds these checks into its one report, in the
//! same snapshot as the ledger, shop and receipt checks; `fsx-server
//! inventory reconcile` still runs them on their own.

use crate::StorageError;
use rusqlite::Connection;

/// Named inventory invariants: each query returns one TEXT column per
/// offending row, so an empty result passes.
pub(crate) const CHECKS: &[(&str, &str)] = &[
    (
        // A container's version advances once per operation that touched it:
        // one that moved stock, replaced an instance's metadata or (a bag) set
        // its limits.
        "containerVersionsMatchMovements",
        "SELECT CAST(c.container_id AS TEXT) FROM containers c WHERE c.version <> \
         c.opening_version + (SELECT count(*) FROM ( \
           SELECT m.key_id FROM stock_movements m \
            WHERE m.source_id = c.container_id OR m.destination_id = c.container_id \
           UNION SELECT x.key_id FROM instance_changes x WHERE x.container_id = c.container_id \
           UNION SELECT b.key_id FROM bag_limit_changes b WHERE c.kind = 'bag' \
             AND b.character_id = c.character_id)) \
         ORDER BY c.container_id",
    ),
    (
        // Each container, bags, merchant stock, stashes and drops alike,
        // holds exactly what flowed in minus what flowed out.
        "unitsConservedPerContainer",
        "SELECT CAST(c AS TEXT) || ':' || i FROM (SELECT c, i, sum(q) AS d FROM ( \
           SELECT destination_id AS c, item_id AS i, quantity AS q FROM stock_movements \
             WHERE destination_id IS NOT NULL \
           UNION ALL SELECT source_id, item_id, -quantity FROM stock_movements \
             WHERE source_id IS NOT NULL \
           UNION ALL SELECT container_id, item_id, -quantity FROM item_stacks \
         ) GROUP BY c, i HAVING d <> 0) ORDER BY c, i",
    ),
    (
        // Each item's units in all containers equal issuance minus removal
        // (a drop's closing removes what it still held).
        "unitsConservedPerItem",
        "SELECT i FROM (SELECT i, sum(q) AS d FROM ( \
           SELECT item_id AS i, quantity AS q FROM stock_movements WHERE source_id IS NULL \
           UNION ALL SELECT item_id, -quantity FROM stock_movements WHERE destination_id IS NULL \
           UNION ALL SELECT item_id, -quantity FROM item_stacks \
         ) GROUP BY i HAVING d <> 0) ORDER BY i",
    ),
    (
        "stacksWithinLimits",
        "SELECT CAST(s.container_id AS TEXT) || ':' || s.slot FROM item_stacks s \
         JOIN item_definitions d ON d.item_id = s.item_id \
         JOIN containers c ON c.container_id = s.container_id \
         WHERE s.quantity > d.stack_limit OR s.slot > c.slot_limit \
         ORDER BY s.container_id, s.slot",
    ),
    (
        "massWithinLimits",
        "SELECT CAST(c.container_id AS TEXT) FROM containers c WHERE c.mass_limit_g < \
         (SELECT coalesce(sum(s.quantity * d.mass_g), 0) FROM item_stacks s \
          JOIN item_definitions d ON d.item_id = s.item_id WHERE s.container_id = c.container_id) \
         ORDER BY c.container_id",
    ),
    (
        // Stock moves only under a committed operation.
        "movementsHaveCommittedReceipts",
        "SELECT CAST(m.movement_id AS TEXT) FROM stock_movements m \
         LEFT JOIN operation_receipts r ON r.key_id = m.key_id \
         WHERE r.status IS NOT 'committed' ORDER BY m.movement_id",
    ),
    (
        "inventoryReceiptsHaveOneMovement",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r WHERE r.status = 'committed' \
         AND r.command IN ('inventory.move', 'inventory.issue', 'inventory.grant', \
           'inventory.take') \
         AND (SELECT count(*) FROM stock_movements m WHERE m.key_id = r.key_id) <> 1 \
         ORDER BY r.sequence",
    ),
    (
        // A movement matches its receipt's intent; a move stays inside the
        // actor's own bag; an issuance has no source. A pruned receipt keeps
        // no intent: only its structural links count.
        "movementsMatchTheirIntents",
        "SELECT CAST(m.movement_id AS TEXT) FROM stock_movements m \
         JOIN operation_receipts r ON r.key_id = m.key_id \
         JOIN operation_keys k ON k.key_id = m.key_id WHERE \
         (r.command = 'inventory.move' AND ((r.pruned_at IS NULL \
             AND (m.item_id IS NOT json_extract(r.intent, '$[4]') \
             OR m.quantity IS NOT json_extract(r.intent, '$[5]'))) \
           OR m.source_id IS NOT m.destination_id \
           OR m.source_id IS NOT (SELECT b.container_id FROM containers b WHERE b.kind = 'bag' \
                                  AND b.character_id = k.actor_id AND k.actor_kind = 'character'))) \
         OR (r.command = 'inventory.issue' AND ((r.pruned_at IS NULL \
             AND (m.item_id IS NOT json_extract(r.intent, '$[2]') \
             OR m.quantity IS NOT json_extract(r.intent, '$[3]'))) \
           OR m.source_id IS NOT NULL OR m.grant_key IS NULL \
           OR m.destination_id IS NOT (SELECT b.container_id FROM containers b WHERE b.kind = 'bag' \
                                       AND b.character_id = k.actor_id AND k.actor_kind = 'character'))) \
         ORDER BY m.movement_id",
    ),
    (
        // A transfer moves one stack between containers the actor may reach
        // (its bag, a shared stash, its own per-character stash, a drop),
        // with its bag on one side unless it stays inside one container, and
        // as its intent says.
        "transfersMatchTheirIntents",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         JOIN operation_keys k ON k.key_id = r.key_id \
         WHERE r.command = 'inventory.transfer' AND r.status = 'committed' AND ( \
           k.actor_kind <> 'character' \
           OR (SELECT count(*) FROM stock_movements m WHERE m.key_id = r.key_id) <> 1 \
           OR EXISTS (SELECT 1 FROM stock_movements m \
             JOIN containers s ON s.container_id = m.source_id \
             JOIN containers d ON d.container_id = m.destination_id \
             WHERE m.key_id = r.key_id AND ( \
               NOT ((s.kind = 'bag' AND s.character_id = k.actor_id) \
                 OR (s.kind = 'stash' AND (s.character_id IS NULL OR s.character_id = k.actor_id)) \
                 OR s.kind IN ('drop', 'vehicle')) \
               OR NOT ((d.kind = 'bag' AND d.character_id = k.actor_id) \
                 OR (d.kind = 'stash' AND (d.character_id IS NULL OR d.character_id = k.actor_id)) \
                 OR d.kind IN ('drop', 'vehicle')) \
               OR NOT (s.kind = 'bag' OR d.kind = 'bag' OR s.container_id = d.container_id) \
               OR (s.kind = 'bag' AND d.kind = 'bag') \
               OR (r.pruned_at IS NULL AND ( \
                 m.item_id IS NOT json_extract(r.intent, '$[6]') \
                 OR m.quantity IS NOT json_extract(r.intent, '$[7]') \
                 OR s.kind IS NOT json_extract(r.intent, '$[2][0]') \
                 OR coalesce(s.stash_id, s.drop_id, s.vehicle_id) \
                   IS NOT json_extract(r.intent, '$[2][1]') \
                 OR s.part IS NOT json_extract(r.intent, '$[2][2]') \
                 OR d.kind IS NOT json_extract(r.intent, '$[4][0]') \
                 OR coalesce(d.stash_id, d.drop_id, d.vehicle_id) \
                   IS NOT json_extract(r.intent, '$[4][1]') \
                 OR d.part IS NOT json_extract(r.intent, '$[4][2]'))))) \
           OR NOT EXISTS (SELECT 1 FROM stock_movements m WHERE m.key_id = r.key_id \
             AND m.destination_id IS NOT NULL AND m.source_id IS NOT NULL)) \
         ORDER BY r.sequence",
    ),
    (
        // A drop opens with one movement from the actor's bag, where and
        // in the bucket its intent says.
        "dropsMatchTheirIntents",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         JOIN operation_keys k ON k.key_id = r.key_id \
         WHERE r.command = 'inventory.drop' AND r.status = 'committed' AND ( \
           (SELECT count(*) FROM stock_movements m WHERE m.key_id = r.key_id) <> 1 \
           OR NOT EXISTS (SELECT 1 FROM stock_movements m \
             JOIN containers s ON s.container_id = m.source_id \
             JOIN containers d ON d.container_id = m.destination_id \
             WHERE m.key_id = r.key_id AND k.actor_kind = 'character' \
             AND s.kind = 'bag' AND s.character_id = k.actor_id AND d.kind = 'drop' \
             AND d.opening_version = 0 \
             AND (r.pruned_at IS NOT NULL OR ( \
               m.item_id = json_extract(r.intent, '$[3]') \
               AND m.quantity = json_extract(r.intent, '$[4]') \
               AND d.pos_x = json_extract(r.intent, '$[6][0]') \
               AND d.pos_y = json_extract(r.intent, '$[6][1]') \
               AND d.pos_z = json_extract(r.intent, '$[6][2]') \
               AND d.bucket = json_extract(r.intent, '$[7]') \
               AND d.drop_id = json_extract(r.result, '$.dropId'))))) \
         ORDER BY r.sequence",
    ),
    (
        // A give moves one stack from the actor's bag to another
        // character's bag, the one its intent names.
        "givesMatchTheirIntents",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         JOIN operation_keys k ON k.key_id = r.key_id \
         WHERE r.command = 'inventory.give' AND r.status = 'committed' AND ( \
           (SELECT count(*) FROM stock_movements m WHERE m.key_id = r.key_id) <> 1 \
           OR NOT EXISTS (SELECT 1 FROM stock_movements m \
             JOIN containers s ON s.container_id = m.source_id \
             JOIN containers d ON d.container_id = m.destination_id \
             WHERE m.key_id = r.key_id AND k.actor_kind = 'character' \
             AND s.kind = 'bag' AND s.character_id = k.actor_id \
             AND d.kind = 'bag' AND d.character_id <> k.actor_id \
             AND (r.pruned_at IS NOT NULL OR (d.character_id = json_extract(r.intent, '$[2]') \
               AND m.item_id = json_extract(r.intent, '$[4]') \
               AND m.quantity = json_extract(r.intent, '$[5]'))))) \
         ORDER BY r.sequence",
    ),
    (
        // Closing a drop that held items removes each stack under the
        // closing's own key: no destination, the closing's reason, and the
        // drop closed for that reason.
        "dropClosingsMatchTheirRemovals",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         JOIN operation_keys k ON k.key_id = r.key_id \
         WHERE r.command = 'inventory.drop.close' AND (r.status <> 'committed' \
           OR k.actor_kind <> 'account' OR k.resource <> 'fsx-operator' \
           OR NOT EXISTS (SELECT 1 FROM stock_movements m WHERE m.key_id = r.key_id) \
           OR EXISTS (SELECT 1 FROM stock_movements m \
             LEFT JOIN containers c ON c.container_id = m.source_id \
             WHERE m.key_id = r.key_id AND (c.kind IS NOT 'drop' \
               OR m.destination_id IS NOT NULL OR m.grant_key IS NOT NULL \
               OR k.actor_id IS NOT 'drop:' || c.drop_id \
               OR m.reason NOT IN ('drop.expired', 'drop.cleared') \
               OR c.closed_reason IS NOT substr(m.reason, 6) \
               OR (r.pruned_at IS NULL AND (m.reason IS NOT json_extract(r.intent, '$[3]') \
                 OR c.drop_id IS NOT json_extract(r.intent, '$[2]')))))) \
         ORDER BY r.sequence",
    ),
    (
        "dropKeysOnlyClose",
        "SELECT CAST(k.key_id AS TEXT) FROM operation_keys k \
         LEFT JOIN operation_receipts r ON r.key_id = k.key_id \
         WHERE k.actor_id GLOB 'drop:*' AND r.command IS NOT 'inventory.drop.close' \
         ORDER BY k.key_id",
    ),
    (
        "dropRemovalsOnlyByClosings",
        "SELECT CAST(m.movement_id AS TEXT) FROM stock_movements m \
         LEFT JOIN operation_receipts r ON r.key_id = m.key_id \
         WHERE m.reason IN ('drop.expired', 'drop.cleared') \
           AND r.command IS NOT 'inventory.drop.close' ORDER BY m.movement_id",
    ),
    (
        // Open drops hold items; closed containers are empty and stay
        // closed; every closing is audited once.
        "dropsOpenWhileTheyHoldItems",
        "SELECT CAST(c.container_id AS TEXT) FROM containers c WHERE c.kind = 'drop' \
         AND (c.closed_at IS NULL) <> EXISTS (SELECT 1 FROM item_stacks s \
           WHERE s.container_id = c.container_id) ORDER BY c.container_id",
    ),
    (
        "dropClosingsAuditedOnce",
        "SELECT c.drop_id FROM containers c WHERE c.kind = 'drop' AND c.closed_at IS NOT NULL \
         AND (SELECT count(*) FROM audit_events a WHERE a.action = 'inventory.drop.closed' \
           AND json_extract(a.subject, '$.dropId') = c.drop_id \
           AND json_extract(a.subject, '$.reason') = c.closed_reason) <> 1 \
         ORDER BY c.drop_id",
    ),
    (
        // A per-character stash belongs to a known character (active or
        // soft-deleted, since deletion keeps every owned row), and every
        // configured shared stash has its one container.
        "stashContainersAreWhole",
        "SELECT CAST(c.container_id AS TEXT) FROM containers c WHERE c.kind = 'stash' \
         AND c.character_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM characters h \
           WHERE h.character_id = c.character_id AND h.status IN ('active', 'deleted')) \
         UNION ALL SELECT t.stash_id FROM stashes t WHERE t.owner = 'shared' \
         AND t.removed_at IS NULL AND NOT EXISTS (SELECT 1 FROM containers c \
           WHERE c.kind = 'stash' AND c.stash_id = t.stash_id AND c.character_id IS NULL)",
    ),
    (
        "definitionsMatchTheirHistory",
        "SELECT d.item_id FROM item_definitions d \
         LEFT JOIN item_definition_versions v ON v.item_id = d.item_id AND v.version = d.version \
         WHERE v.item_id IS NULL OR v.label IS NOT d.label OR v.mass_g IS NOT d.mass_g \
           OR v.stack_limit IS NOT d.stack_limit OR v.unique_instances IS NOT d.unique_instances \
           OR (SELECT max(version) FROM item_definition_versions x WHERE x.item_id = d.item_id) <> d.version \
         ORDER BY d.item_id",
    ),
    (
        // A grant issues into the bag of the character its intent names (the
        // actor's by default) with one movement without a source, and records
        // one spend of its resource's budget.
        "grantsMatchTheirMovements",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         JOIN operation_keys k ON k.key_id = r.key_id \
         WHERE r.command = 'inventory.grant' AND r.status = 'committed' AND ( \
           k.actor_kind <> 'character' \
           OR (SELECT count(*) FROM stock_movements m WHERE m.key_id = r.key_id) <> 1 \
           OR (SELECT count(*) FROM grant_spends g WHERE g.key_id = r.key_id) <> 1 \
           OR NOT EXISTS (SELECT 1 FROM stock_movements m \
             JOIN containers d ON d.container_id = m.destination_id \
             JOIN grant_spends g ON g.key_id = m.key_id \
             WHERE m.key_id = r.key_id AND m.source_id IS NULL AND m.grant_key IS NULL \
             AND d.kind = 'bag' AND m.reason GLOB 'grant:?*' AND g.budget = 'grant_items' \
             AND g.resource = k.resource AND g.subject = m.item_id AND g.quantity = m.quantity \
             AND (r.pruned_at IS NOT NULL OR ( \
               d.character_id = coalesce(json_extract(r.intent, '$[2]'), k.actor_id) \
               AND m.item_id = json_extract(r.intent, '$[3]') \
               AND m.quantity = json_extract(r.intent, '$[4]') \
               AND m.reason = 'grant:' || json_extract(r.intent, '$[6]'))))) \
         ORDER BY r.sequence",
    ),
    (
        // A take removes from one bag, the one its intent names, with one
        // movement without a destination.
        "takesMatchTheirMovements",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         JOIN operation_keys k ON k.key_id = r.key_id \
         WHERE r.command = 'inventory.take' AND r.status = 'committed' AND ( \
           k.actor_kind <> 'character' \
           OR (SELECT count(*) FROM stock_movements m WHERE m.key_id = r.key_id) <> 1 \
           OR NOT EXISTS (SELECT 1 FROM stock_movements m \
             JOIN containers s ON s.container_id = m.source_id \
             WHERE m.key_id = r.key_id AND m.destination_id IS NULL AND m.grant_key IS NULL \
             AND s.kind = 'bag' AND m.reason GLOB 'take:?*' \
             AND (r.pruned_at IS NOT NULL OR ( \
               s.character_id = coalesce(json_extract(r.intent, '$[2]'), k.actor_id) \
               AND m.item_id = json_extract(r.intent, '$[4]') \
               AND m.quantity = json_extract(r.intent, '$[5]') \
               AND m.reason = 'take:' || json_extract(r.intent, '$[7]'))))) \
         ORDER BY r.sequence",
    ),
    (
        // Only grants and takes move stock with their reasons.
        "grantAndTakeMovementsHaveTheirReceipts",
        "SELECT CAST(m.movement_id AS TEXT) FROM stock_movements m \
         LEFT JOIN operation_receipts r ON r.key_id = m.key_id \
         WHERE (m.reason GLOB 'grant:*' \
              AND r.command NOT IN ('inventory.grant', 'inventory.grantTo')) \
            OR (m.reason GLOB 'take:*' \
              AND r.command NOT IN ('inventory.take', 'inventory.takeItem', 'inventory.takeFrom')) \
         ORDER BY m.movement_id",
    ),
    (
        // A budget spend belongs to a committed grant or registration of
        // the same resource, of its subject: an item, a model, or `*` for
        // a total over models.
        "grantSpendsMatchTheirReceipts",
        "SELECT CAST(g.spend_id AS TEXT) FROM grant_spends g \
         JOIN operation_keys k ON k.key_id = g.key_id \
         LEFT JOIN operation_receipts r ON r.key_id = g.key_id \
         WHERE r.status IS NOT 'committed' OR k.resource <> g.resource \
           OR (g.budget = 'grant_items' \
             AND r.command NOT IN ('inventory.grant', 'inventory.grantTo')) \
           OR (g.budget = 'register_vehicles' AND ( \
             r.command NOT IN ('vehicle.register', 'vehicle.registerAny') \
             OR g.quantity <> 1 OR NOT EXISTS (SELECT 1 FROM vehicle_changes c \
               JOIN vehicles v ON v.vehicle_id = c.vehicle_id \
               WHERE c.key_id = g.key_id AND c.action = 'register' \
                 AND g.subject IN (v.model, '*')))) \
         ORDER BY g.spend_id",
    ),
    (
        // A unique item's stack holds one unit, its own live instance; a
        // fungible item's stack holds none.
        "uniqueStacksHoldTheirInstances",
        "SELECT CAST(s.container_id AS TEXT) || ':' || s.slot FROM item_stacks s \
         JOIN item_definitions d ON d.item_id = s.item_id \
         LEFT JOIN item_instances i ON i.instance_id = s.instance_id \
         WHERE (d.unique_instances = 1) <> (s.instance_id IS NOT NULL) \
           OR (s.instance_id IS NOT NULL AND (s.quantity <> 1 OR i.item_id IS NOT s.item_id \
             OR i.removed_key_id IS NOT NULL)) \
         ORDER BY s.container_id, s.slot",
    ),
    (
        // An instance is live exactly while one stack holds it.
        "instancesLiveWhileHeld",
        "SELECT i.instance_id FROM item_instances i \
         WHERE (i.removed_key_id IS NULL) <> EXISTS (SELECT 1 FROM item_stacks s \
           WHERE s.instance_id = i.instance_id) ORDER BY i.instance_id",
    ),
    (
        // Each container holds exactly the instances that moved in minus
        // those that moved out.
        "instancesConservedPerContainer",
        "SELECT CAST(c AS TEXT) || ':' || i FROM (SELECT c, i, sum(q) AS d FROM ( \
           SELECT m.destination_id AS c, x.instance_id AS i, 1 AS q FROM instance_movements x \
             JOIN stock_movements m ON m.movement_id = x.movement_id \
             WHERE m.destination_id IS NOT NULL \
           UNION ALL SELECT m.source_id, x.instance_id, -1 FROM instance_movements x \
             JOIN stock_movements m ON m.movement_id = x.movement_id \
             WHERE m.source_id IS NOT NULL \
           UNION ALL SELECT container_id, instance_id, -1 FROM item_stacks \
             WHERE instance_id IS NOT NULL \
         ) GROUP BY c, i HAVING d <> 0) ORDER BY c, i",
    ),
    (
        // Each instance was issued once, by the operation that minted it,
        // and ended at most once, by the removal that ended it.
        "instancesIssuedAndEndedOnce",
        "SELECT i.instance_id FROM item_instances i WHERE \
           (SELECT count(*) FROM instance_movements x JOIN stock_movements m \
             ON m.movement_id = x.movement_id \
             WHERE x.instance_id = i.instance_id AND m.source_id IS NULL) <> 1 \
           OR NOT EXISTS (SELECT 1 FROM instance_movements x JOIN stock_movements m \
             ON m.movement_id = x.movement_id WHERE x.instance_id = i.instance_id \
             AND m.source_id IS NULL AND m.key_id = i.issued_key_id) \
           OR (SELECT count(*) FROM instance_movements x JOIN stock_movements m \
             ON m.movement_id = x.movement_id \
             WHERE x.instance_id = i.instance_id AND m.destination_id IS NULL) \
             <> (i.removed_key_id IS NOT NULL) \
           OR (i.removed_key_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM instance_movements x \
             JOIN stock_movements m ON m.movement_id = x.movement_id \
             WHERE x.instance_id = i.instance_id AND m.destination_id IS NULL \
             AND m.key_id = i.removed_key_id)) \
         ORDER BY i.instance_id",
    ),
    (
        // A movement that lists instances lists one per unit.
        "instanceMovementsOnePerUnit",
        "SELECT CAST(m.movement_id AS TEXT) FROM stock_movements m \
         WHERE EXISTS (SELECT 1 FROM instance_movements x WHERE x.movement_id = m.movement_id) \
         AND m.quantity <> (SELECT count(*) FROM instance_movements x \
           WHERE x.movement_id = m.movement_id) ORDER BY m.movement_id",
    ),
    (
        // A metadata change belongs to a committed inventory.setMetadata
        // in the bag of the character its intent names, as its intent says;
        // an instance's metadata is its last change's.
        "metadataChangesMatchTheirReceipts",
        "SELECT CAST(x.change_id AS TEXT) FROM instance_changes x \
         JOIN operation_keys k ON k.key_id = x.key_id \
         LEFT JOIN operation_receipts r ON r.key_id = x.key_id \
         JOIN containers c ON c.container_id = x.container_id \
         WHERE r.status IS NOT 'committed' OR r.command IS NOT 'inventory.setMetadata' \
           OR c.kind <> 'bag' OR k.actor_kind <> 'character' \
           OR (SELECT count(*) FROM instance_changes y WHERE y.key_id = x.key_id) <> 1 \
           OR (r.pruned_at IS NULL AND ( \
             c.character_id IS NOT coalesce(json_extract(r.intent, '$[2]'), k.actor_id) \
             OR x.instance_id IS NOT json_extract(r.intent, '$[4]') \
             OR json(x.metadata) IS NOT json_extract(r.intent, '$[5]'))) \
         UNION ALL SELECT i.instance_id FROM item_instances i WHERE i.metadata IS NOT \
           coalesce((SELECT x.metadata FROM instance_changes x WHERE x.instance_id = i.instance_id \
             ORDER BY x.change_id DESC LIMIT 1), i.metadata)",
    ),
    (
        "metadataReceiptsHaveOneChange",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         WHERE r.command = 'inventory.setMetadata' AND r.status = 'committed' \
         AND (SELECT count(*) FROM instance_changes x WHERE x.key_id = r.key_id) <> 1 \
         ORDER BY r.sequence",
    ),
];

/// With the module enabled, every active character has its bag.
pub(crate) const BAGS: (&str, &str) = (
    "everyCharacterHasABag",
    "SELECT c.character_id FROM characters c WHERE c.status = 'active' AND NOT EXISTS \
     (SELECT 1 FROM containers b WHERE b.kind = 'bag' AND b.character_id = c.character_id) \
     ORDER BY c.character_id",
);

/// Inventory totals for a reconcile report.
pub(crate) const TOTALS: &[(&str, &str)] = &[
    ("containers", "SELECT count(*) FROM containers"),
    (
        "stashContainers",
        "SELECT count(*) FROM containers WHERE kind = 'stash'",
    ),
    (
        "openDrops",
        "SELECT count(*) FROM containers WHERE kind = 'drop' AND closed_at IS NULL",
    ),
    (
        "closedDrops",
        "SELECT count(*) FROM containers WHERE kind = 'drop' AND closed_at IS NOT NULL",
    ),
    ("stacks", "SELECT count(*) FROM item_stacks"),
    (
        "units",
        "SELECT coalesce(sum(quantity), 0) FROM item_stacks",
    ),
    ("movements", "SELECT count(*) FROM stock_movements"),
    (
        "liveInstances",
        "SELECT count(*) FROM item_instances WHERE removed_key_id IS NULL",
    ),
    (
        "endedInstances",
        "SELECT count(*) FROM item_instances WHERE removed_key_id IS NOT NULL",
    ),
    (
        "vehicleContainers",
        "SELECT count(*) FROM containers WHERE kind = 'vehicle'",
    ),
];

/// The checks that apply: every inventory check, and the bag check when
/// the module is enabled.
pub(crate) fn checks(
    bags_required: bool,
) -> impl Iterator<Item = &'static (&'static str, &'static str)> {
    CHECKS.iter().chain(bags_required.then_some(&BAGS))
}

/// The result of every check, in a fixed order, and world totals.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub checks: Vec<(&'static str, bool)>,
    pub containers: i64,
    pub stacks: i64,
    pub units: i64,
    pub movements: i64,
}

impl Report {
    pub fn passed(&self) -> bool {
        self.checks.iter().all(|(_, ok)| *ok)
    }

    /// Names of the checks that failed.
    pub fn failed(&self) -> Vec<&'static str> {
        self.checks
            .iter()
            .filter(|(_, ok)| !ok)
            .map(|(name, _)| *name)
            .collect()
    }
}

/// Run every inventory check in one read transaction. `bags_required`
/// adds the one-bag-per-character check, for worlds with the inventory
/// module enabled.
pub fn reconcile(conn: &Connection, bags_required: bool) -> Result<Report, StorageError> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| StorageError::failed("inventory reconcile", e))?;
    let q = |sql: &str| -> Result<i64, StorageError> {
        tx.query_row(sql, [], |r| r.get(0))
            .map_err(|e| StorageError::failed("inventory reconcile", e))
    };
    let mut checks = Vec::new();
    for (name, sql) in self::checks(bags_required) {
        checks.push((*name, q(&format!("SELECT NOT EXISTS ({sql})"))? == 1));
    }
    let total = |name: &str| -> Result<i64, StorageError> {
        let sql = TOTALS
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, sql)| *sql)
            .ok_or_else(|| StorageError::Failed(format!("no inventory total {name}")))?;
        q(sql)
    };
    Ok(Report {
        checks,
        containers: total("containers")?,
        stacks: total("stacks")?,
        units: total("units")?,
        movements: total("movements")?,
    })
}
