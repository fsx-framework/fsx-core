// SPDX-License-Identifier: GPL-3.0-only
//! Independent group checks for `fsx-server reconcile`. Each is a query for
//! offending rows. The membership journal is append-only, so replaying it
//! must give today's memberships and primary groups exactly; every journal
//! entry links a committed group receipt or an offline supervisor grant.

/// `(name, query)`: each query returns one TEXT column per offending row.
pub(crate) const CHECKS: &[(&str, &str)] = &[
    (
        // A membership's grade is the one its latest journal entry set, and
        // a membership the journal still holds exists.
        "membershipsMatchTheirJournal",
        "SELECT cg.character_id || ':' || cg.group_id FROM character_groups cg \
         WHERE cg.grade IS NOT (SELECT c.new_grade FROM group_changes c \
           WHERE c.character_id = cg.character_id AND c.group_id = cg.group_id \
           AND c.change IN ('joined', 'regraded', 'left') ORDER BY c.change_id DESC LIMIT 1) \
         UNION ALL \
         SELECT c.character_id || ':' || c.group_id FROM group_changes c \
         WHERE c.change IN ('joined', 'regraded') AND c.change_id = (SELECT max(x.change_id) \
             FROM group_changes x WHERE x.character_id = c.character_id \
             AND x.group_id = c.group_id AND x.change IN ('joined', 'regraded', 'left')) \
           AND NOT EXISTS (SELECT 1 FROM character_groups cg \
             WHERE cg.character_id = c.character_id AND cg.group_id = c.group_id)",
    ),
    (
        // Per character and group: a primary is the latest primary change of
        // its group, and a group whose latest primary change set it is still
        // primary.
        "primaryMatchesItsJournal",
        "SELECT p.character_id || ':' || p.group_id FROM character_primary_groups p \
         WHERE 'primary_set' IS NOT (SELECT c.change FROM group_changes c \
           WHERE c.character_id = p.character_id AND c.group_id = p.group_id \
           AND c.change IN ('primary_set', 'primary_cleared') ORDER BY c.change_id DESC LIMIT 1) \
         UNION ALL \
         SELECT c.character_id || ':' || c.group_id FROM group_changes c \
         WHERE c.change = 'primary_set' AND c.change_id = (SELECT max(x.change_id) \
             FROM group_changes x WHERE x.character_id = c.character_id \
             AND x.group_id = c.group_id AND x.change IN ('primary_set', 'primary_cleared')) \
           AND NOT EXISTS (SELECT 1 FROM character_primary_groups p \
             WHERE p.character_id = c.character_id AND p.group_id = c.group_id)",
    ),
    (
        // A primary has its group's type, and that type allows a primary.
        "primariesFollowTheirType",
        "SELECT p.character_id || ':' || p.group_id FROM character_primary_groups p \
         LEFT JOIN group_definitions d ON d.group_id = p.group_id \
         WHERE d.group_type IS NOT p.group_type OR EXISTS (SELECT 1 FROM group_types t \
           WHERE t.group_type = p.group_type AND t.primary_allowed = 0) \
         ORDER BY 1",
    ),
    (
        // A journal entry links a committed group receipt's audit event (a
        // staff change's with its reason), an offline grant's event with
        // the operator's reason, or a policy revision's with its reason.
        "groupChangesHaveCommittedReceipts",
        "SELECT CAST(c.change_id AS TEXT) FROM group_changes c \
         JOIN audit_events a ON a.event_id = c.event_id \
         LEFT JOIN operation_receipts r ON r.sequence = a.sequence \
         WHERE (a.sequence IS NULL AND (a.action NOT IN ('groups.grant', 'groups.policy') \
             OR c.reason IS NULL)) \
           OR (a.sequence IS NOT NULL AND (r.status IS NOT 'committed' \
             OR (r.command IN ('groups.assign', 'groups.remove', 'groups.setPrimary') \
               AND c.reason IS NOT NULL) \
             OR (r.command IN ('groups.assignAny', 'groups.removeAny', 'groups.setPrimaryAny') \
               AND (c.reason IS NULL OR (r.pruned_at IS NULL \
                 AND c.reason IS NOT json_extract(r.intent, '$[#-1]')))) \
             OR r.command NOT IN ('groups.assign', 'groups.remove', 'groups.setPrimary', \
               'groups.assignAny', 'groups.removeAny', 'groups.setPrimaryAny'))) \
         ORDER BY c.change_id",
    ),
    (
        // A declined group command changed nothing; a committed removal left.
        "groupReceiptsHaveTheirChanges",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         WHERE r.command IN ('groups.assign', 'groups.remove', 'groups.setPrimary', \
           'groups.assignAny', 'groups.removeAny', 'groups.setPrimaryAny') AND ( \
           (r.status <> 'committed' AND EXISTS (SELECT 1 FROM group_changes c \
             JOIN audit_events a ON a.event_id = c.event_id WHERE a.sequence = r.sequence)) \
           OR (r.status = 'committed' AND r.command IN ('groups.remove', 'groups.removeAny') \
             AND NOT EXISTS (SELECT 1 FROM group_changes c \
               JOIN audit_events a ON a.event_id = c.event_id \
               WHERE a.sequence = r.sequence AND c.change = 'left'))) \
         ORDER BY r.sequence",
    ),
];

/// Group totals for the reconcile report.
pub(crate) const TOTALS: &[(&str, &str)] = &[
    ("memberships", "SELECT count(*) FROM character_groups"),
    (
        "primaryGroups",
        "SELECT count(*) FROM character_primary_groups",
    ),
    ("groupTypes", "SELECT count(*) FROM group_types"),
    ("journalEntries", "SELECT count(*) FROM group_changes"),
];
