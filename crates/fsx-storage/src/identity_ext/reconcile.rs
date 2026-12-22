// SPDX-License-Identifier: GPL-3.0-only
//! Independent invariant checks for the identity extensions. Read-only.

/// `(name, query)`: each query returns one TEXT column per offending row.
pub(crate) const CHECKS: &[(&str, &str)] = &[
    (
        "activeSlotsUnique",
        "SELECT account_id || ':' || slot FROM characters WHERE status = 'active' \
         GROUP BY account_id, slot HAVING count(*) > 1",
    ),
    (
        "deletedHaveTimestamp",
        "SELECT character_id FROM characters \
         WHERE (status <> 'active') <> (deleted_at IS NOT NULL)",
    ),
    (
        "dataChangesHaveCommittedReceipts",
        "SELECT CAST(c.change_id AS TEXT) FROM data_changes c \
         LEFT JOIN operation_receipts r ON r.key_id = c.key_id \
         WHERE r.status IS NOT 'committed' OR r.command IS NOT 'data.set'",
    ),
    (
        "dataKeysMatchLatestChange",
        "SELECT d.character_id || ':' || d.namespace || ':' || d.key FROM character_data d \
         WHERE d.version IS NOT (SELECT c.version FROM data_changes c \
           WHERE c.character_id = d.character_id AND c.namespace = d.namespace AND c.key = d.key \
           ORDER BY c.change_id DESC LIMIT 1)",
    ),
    (
        "dataNamespacesMatchChanges",
        "SELECT n.character_id || ':' || n.namespace FROM character_data_namespaces n \
         WHERE n.last_version <> coalesce((SELECT max(c.version) FROM data_changes c \
           WHERE c.character_id = n.character_id AND c.namespace = n.namespace AND c.version > 0), 0)",
    ),
    (
        "bansHaveReceiptOrAudit",
        "SELECT b.ban_id FROM bans b WHERE \
         (b.key_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM operation_receipts r \
           WHERE r.key_id = b.key_id AND r.command IN ('moderation.ban', 'moderation.banAny') \
             AND r.status = 'committed')) \
         OR (b.operator IS NOT NULL AND NOT EXISTS (SELECT 1 FROM audit_events a \
           WHERE a.action = 'moderation.ban.offline' \
             AND json_extract(a.subject, '$.banId') = b.ban_id)) \
         OR (b.revoke_key_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM operation_receipts r \
           WHERE r.key_id = b.revoke_key_id AND r.command = 'moderation.unban' AND r.status = 'committed')) \
         OR (b.revoke_operator IS NOT NULL AND NOT EXISTS (SELECT 1 FROM audit_events a \
           WHERE a.action = 'moderation.unban.offline' \
             AND json_extract(a.subject, '$.banId') = b.ban_id))",
    ),
];

/// Totals reported in the reconcile JSON under `totals.identity`.
pub(crate) const TOTALS: &[(&str, &str)] = &[
    (
        "activeCharacters",
        "SELECT count(*) FROM characters WHERE status = 'active'",
    ),
    (
        "deletedCharacters",
        "SELECT count(*) FROM characters WHERE status = 'deleted'",
    ),
    ("profiles", "SELECT count(*) FROM character_profiles"),
    ("publicNumbers", "SELECT count(*) FROM character_numbers"),
    ("dataKeys", "SELECT count(*) FROM character_data"),
    ("dataChanges", "SELECT count(*) FROM data_changes"),
    ("sessions", "SELECT count(*) FROM character_sessions"),
    ("bans", "SELECT count(*) FROM bans"),
];
