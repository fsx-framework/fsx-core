// SPDX-License-Identifier: GPL-3.0-only
//! Independent checks for `fsx-server reconcile`: each licence, name, hide
//! and slot number equals its journal, each journal entry made online has its
//! committed receipt, account data keys match their latest change, and the
//! limits hold.

/// Each check names the rows that break it.
pub const CHECKS: &[(&str, &str)] = &[
    (
        "licenseChangesHaveCommittedReceipts",
        "SELECT CAST(c.change_id AS TEXT) FROM license_changes c \
         LEFT JOIN operation_receipts r ON r.key_id = c.key_id \
         WHERE r.status IS NOT 'committed' \
            OR r.command NOT IN ('licenses.issue', 'licenses.suspend', 'licenses.revoke')",
    ),
    (
        "licensesMatchLatestChange",
        "SELECT l.character_id || ':' || l.license_id FROM character_licenses l \
         WHERE NOT EXISTS (SELECT 1 FROM license_changes c \
           WHERE c.character_id = l.character_id AND c.license_id = l.license_id \
           AND c.version = l.version AND c.status = l.status \
           AND c.issued_at_ms = l.issued_at_ms \
           AND c.expires_at_ms IS l.expires_at_ms \
           AND c.suspended_until_ms IS l.suspended_until_ms \
           AND c.version = (SELECT max(x.version) FROM license_changes x \
             WHERE x.character_id = l.character_id AND x.license_id = l.license_id)) \
         UNION ALL SELECT c.character_id || ':' || c.license_id FROM license_changes c \
         WHERE NOT EXISTS (SELECT 1 FROM character_licenses l \
           WHERE l.character_id = c.character_id AND l.license_id = c.license_id) \
         GROUP BY c.character_id, c.license_id",
    ),
    (
        "namesMatchRenames",
        "SELECT c.character_id FROM characters c \
         JOIN character_renames r ON r.rename_id = (SELECT max(x.rename_id) \
           FROM character_renames x WHERE x.character_id = c.character_id) \
         WHERE c.display_name IS NOT r.new_name \
         UNION ALL SELECT p.character_id FROM character_profiles p \
         JOIN character_renames r ON r.rename_id = (SELECT max(x.rename_id) \
           FROM character_renames x WHERE x.character_id = p.character_id \
           AND x.new_first IS NOT NULL) \
         WHERE p.first_name IS NOT r.new_first OR p.last_name IS NOT r.new_last",
    ),
    (
        "hiddenCharactersMatchHides",
        "SELECT c.character_id FROM characters c \
         WHERE (c.status = 'hidden') <> EXISTS (SELECT 1 FROM character_hides h \
           WHERE h.character_id = c.character_id)",
    ),
    (
        "accountSlotsMatchChanges",
        "SELECT s.account_id FROM account_slots s \
         WHERE s.slots IS NOT (SELECT c.slots FROM account_slot_changes c \
           WHERE c.account_id = s.account_id ORDER BY c.change_id DESC LIMIT 1) \
         UNION ALL SELECT DISTINCT c.account_id FROM account_slot_changes c \
         WHERE NOT EXISTS (SELECT 1 FROM account_slots s WHERE s.account_id = c.account_id)",
    ),
    (
        "activeSlotsWithinAccountSlots",
        "SELECT c.character_id FROM characters c \
         WHERE c.status = 'active' \
         AND c.slot > coalesce((SELECT s.slots FROM account_slots s \
           WHERE s.account_id = c.account_id), 16)",
    ),
    (
        "adminChangesHaveCommittedReceipts",
        "SELECT 'rename:' || r.rename_id FROM character_renames r \
         LEFT JOIN operation_receipts o ON o.key_id = r.key_id \
         WHERE r.key_id IS NOT NULL \
           AND (o.status IS NOT 'committed' OR o.command IS NOT 'character.rename') \
         UNION ALL SELECT 'hide:' || h.character_id FROM character_hides h \
         LEFT JOIN operation_receipts o ON o.key_id = h.key_id \
         WHERE h.key_id IS NOT NULL \
           AND (o.status IS NOT 'committed' OR o.command IS NOT 'character.forceDelete') \
         UNION ALL SELECT 'slots:' || s.change_id FROM account_slot_changes s \
         LEFT JOIN operation_receipts o ON o.key_id = s.key_id \
         WHERE s.key_id IS NOT NULL \
           AND (o.status IS NOT 'committed' OR o.command IS NOT 'character.setSlots')",
    ),
    (
        "accountTokensWithinLimit",
        "SELECT account_id FROM account_tokens GROUP BY account_id HAVING count(*) > 16",
    ),
    (
        "accountDataChangesHaveCommittedReceipts",
        "SELECT CAST(c.change_id AS TEXT) FROM account_data_changes c \
         LEFT JOIN operation_receipts r ON r.key_id = c.key_id \
         WHERE r.status IS NOT 'committed' OR r.command IS NOT 'data.setAccount'",
    ),
    (
        "accountDataKeysMatchLatestChange",
        "SELECT d.account_id || ':' || d.namespace || ':' || d.key FROM account_data d \
         WHERE d.version IS NOT (SELECT c.version FROM account_data_changes c \
           WHERE c.account_id = d.account_id AND c.namespace = d.namespace AND c.key = d.key \
           ORDER BY c.change_id DESC LIMIT 1)",
    ),
    (
        "accountDataNamespacesMatchChanges",
        "SELECT n.account_id || ':' || n.namespace FROM account_data_namespaces n \
         WHERE n.last_version <> coalesce((SELECT max(c.version) FROM account_data_changes c \
           WHERE c.account_id = n.account_id AND c.namespace = n.namespace AND c.version > 0), 0)",
    ),
    (
        "antiCheatBansHaveEvidence",
        "SELECT b.ban_id FROM bans b JOIN operation_receipts r ON r.key_id = b.key_id \
         WHERE r.command = 'moderation.banAny' \
         AND NOT EXISTS (SELECT 1 FROM ban_evidence e WHERE e.ban_id = b.ban_id) \
         UNION ALL SELECT e.ban_id FROM ban_evidence e JOIN bans b ON b.ban_id = e.ban_id \
         LEFT JOIN operation_receipts r ON r.key_id = b.key_id \
         WHERE r.command IS NOT 'moderation.banAny'",
    ),
];

/// Totals under `totals.identity` in the reconcile report.
pub const TOTALS: &[(&str, &str)] = &[
    ("licenses", "SELECT count(*) FROM character_licenses"),
    ("licenseChanges", "SELECT count(*) FROM license_changes"),
    ("renames", "SELECT count(*) FROM character_renames"),
    (
        "hiddenCharacters",
        "SELECT count(*) FROM characters WHERE status = 'hidden'",
    ),
    ("accountSlotOverrides", "SELECT count(*) FROM account_slots"),
    ("accountTokens", "SELECT count(*) FROM account_tokens"),
    ("banTokens", "SELECT count(*) FROM ban_tokens"),
    ("accountDataKeys", "SELECT count(*) FROM account_data"),
    (
        "accountDataChanges",
        "SELECT count(*) FROM account_data_changes",
    ),
];
