-- SPDX-License-Identifier: GPL-3.0-only
-- 0003 groups: versioned group definitions and grades, durable membership,
-- the primary group and the membership change journal. Duty is session-only
-- and never stored. Applied migrations are immutable: change the schema with
-- a new file.

-- One row per applied configuration of group definitions. The digest
-- identifies the policy text; a policy may return to an earlier digest.
CREATE TABLE group_policy_revisions (
    revision INTEGER PRIMARY KEY CHECK (revision > 0),
    digest TEXT NOT NULL CHECK (length(digest) = 64 AND digest NOT GLOB '*[^0-9a-f]*'),
    applied_at INTEGER NOT NULL
) STRICT;

-- A definition names its manager grade, which must be one of its grades.
-- Grades refer back to their definition, so that reference is deferred.
CREATE TABLE group_definitions (
    group_id TEXT PRIMARY KEY CHECK (length(group_id) BETWEEN 1 AND 48
        AND group_id GLOB '[a-z]*' AND group_id NOT GLOB '*[^a-z0-9._-]*'),
    label TEXT NOT NULL CHECK (length(label) BETWEEN 1 AND 48 AND length(CAST(label AS BLOB)) <= 192),
    manager_min_grade INTEGER NOT NULL CHECK (manager_min_grade BETWEEN 0 AND 255),
    revision INTEGER NOT NULL REFERENCES group_policy_revisions (revision) ON DELETE RESTRICT,
    FOREIGN KEY (group_id, manager_min_grade) REFERENCES group_grades (group_id, grade)
        DEFERRABLE INITIALLY DEFERRED
) STRICT;

CREATE TABLE group_grades (
    group_id TEXT NOT NULL REFERENCES group_definitions (group_id) ON DELETE RESTRICT,
    grade INTEGER NOT NULL CHECK (grade BETWEEN 0 AND 255),
    label TEXT NOT NULL CHECK (length(label) BETWEEN 1 AND 48 AND length(CAST(label AS BLOB)) <= 192),
    revision INTEGER NOT NULL REFERENCES group_policy_revisions (revision) ON DELETE RESTRICT,
    PRIMARY KEY (group_id, grade)
) STRICT;

-- Membership keyed by character and group, at a defined grade. A grade
-- with members can never be deleted.
CREATE TABLE character_groups (
    character_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    group_id TEXT NOT NULL,
    grade INTEGER NOT NULL,
    PRIMARY KEY (character_id, group_id),
    FOREIGN KEY (group_id, grade) REFERENCES group_grades (group_id, grade) ON DELETE RESTRICT
) STRICT;
CREATE INDEX character_groups_by_group ON character_groups (group_id, character_id);
CREATE INDEX character_groups_by_grade ON character_groups (group_id, grade);

-- At most 16 memberships per character.
CREATE TRIGGER character_groups_bounded BEFORE INSERT ON character_groups
WHEN (SELECT count(*) FROM character_groups WHERE character_id = NEW.character_id) >= 16
BEGIN SELECT RAISE(ABORT, 'a character has at most 16 memberships'); END;

-- The primary group must reference a membership of the same character:
-- a deferred composite key, checked at commit. Deleting a membership that
-- is still primary fails at once (RESTRICT), so removal clears the primary
-- group first in the same transaction.
CREATE TABLE character_primary_groups (
    character_id TEXT PRIMARY KEY,
    group_id TEXT NOT NULL,
    FOREIGN KEY (character_id, group_id) REFERENCES character_groups (character_id, group_id)
        ON DELETE RESTRICT ON UPDATE RESTRICT DEFERRABLE INITIALLY DEFERRED
) STRICT;

-- Append-only journal of membership and primary changes. Each entry links
-- to its audit event: an online change's event carries the receipt
-- sequence; an offline supervisor grant carries the operator's reason.
CREATE TABLE group_changes (
    change_id INTEGER PRIMARY KEY,
    event_id INTEGER NOT NULL REFERENCES audit_events (event_id) ON DELETE RESTRICT,
    character_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    group_id TEXT NOT NULL,
    change TEXT NOT NULL CHECK (change IN ('joined', 'regraded', 'left', 'primary_set', 'primary_cleared')),
    old_grade INTEGER CHECK (old_grade BETWEEN 0 AND 255),
    new_grade INTEGER CHECK (new_grade BETWEEN 0 AND 255),
    reason TEXT CHECK (reason IS NULL OR length(reason) BETWEEN 1 AND 200),
    CHECK ((change = 'joined' AND old_grade IS NULL AND new_grade IS NOT NULL)
        OR (change = 'regraded' AND old_grade IS NOT NULL AND new_grade IS NOT NULL AND old_grade != new_grade)
        OR (change = 'left' AND old_grade IS NOT NULL AND new_grade IS NULL)
        OR (change IN ('primary_set', 'primary_cleared') AND old_grade IS NULL AND new_grade IS NULL))
) STRICT;
CREATE INDEX group_changes_by_event ON group_changes (event_id);
CREATE INDEX group_changes_by_character ON group_changes (character_id, change_id);

CREATE TRIGGER group_changes_append_only BEFORE UPDATE ON group_changes
BEGIN SELECT RAISE(ABORT, 'group changes are append-only'); END;
CREATE TRIGGER group_changes_kept BEFORE DELETE ON group_changes
BEGIN SELECT RAISE(ABORT, 'group changes are kept'); END;
CREATE TRIGGER group_policy_revisions_immutable BEFORE UPDATE ON group_policy_revisions
BEGIN SELECT RAISE(ABORT, 'group policy revisions are immutable'); END;
CREATE TRIGGER group_policy_revisions_kept BEFORE DELETE ON group_policy_revisions
BEGIN SELECT RAISE(ABORT, 'group policy revisions are kept'); END;
