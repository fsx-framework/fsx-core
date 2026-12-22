-- SPDX-License-Identifier: GPL-3.0-only
-- world data and group types: the world data store and group types with one
-- primary group per type. Its number is `WORLD_GROUPS_MIGRATION` in
-- migrate.rs, the only place that names it. Applied migrations are immutable:
-- change the schema with a new file.
--
-- World data. Each resource owns one world namespace. A key's version
-- comes from one counter per namespace, so a key deleted and written again
-- never reuses a version; `world_data_changes` journals every write of a
-- committed `data.setShared` for the reconcile. A namespace holds at most
-- 4,096 keys.
--
-- Group types. A definition names its type (`job` by default) and whether
-- its members start on duty; the configured rules of each type are seeded
-- with the policy like the definitions. A character holds at most one
-- primary group per type, so `character_primary_groups` is rebuilt with a
-- type in its key by SQLite's documented procedure (the runner applies
-- this step with foreign key enforcement off and requires an empty
-- `foreign_key_check`); no table refers to it, and every existing primary
-- becomes the primary of type `job`. Before, setting a primary replaced
-- the old one without a journal entry; one primary per type makes the
-- journal per group, so each primary replaced that way gets its
-- `primary_cleared` entry now, linked to one policy audit event.

CREATE TABLE world_data_namespaces (
    namespace TEXT PRIMARY KEY CHECK (length(namespace) BETWEEN 1 AND 64
        AND namespace NOT GLOB '*[^A-Za-z0-9_-]*'),
    last_version INTEGER NOT NULL CHECK (last_version >= 0)
) STRICT;
CREATE TRIGGER world_data_namespaces_step BEFORE UPDATE ON world_data_namespaces
WHEN NEW.last_version IS NOT OLD.last_version + 1 OR NEW.namespace IS NOT OLD.namespace
BEGIN SELECT RAISE(ABORT, 'a namespace version advances by one'); END;
CREATE TRIGGER world_data_namespaces_kept BEFORE DELETE ON world_data_namespaces
BEGIN SELECT RAISE(ABORT, 'namespace versions are kept'); END;

-- Live keys: a JSON object or array of at most 8 KiB, each at the version
-- its namespace issued for its last write.
CREATE TABLE world_data (
    namespace TEXT NOT NULL REFERENCES world_data_namespaces (namespace) ON DELETE RESTRICT,
    key TEXT NOT NULL CHECK (length(key) BETWEEN 1 AND 64 AND key NOT GLOB '*[^a-z0-9._-]*'),
    value TEXT NOT NULL CHECK (length(CAST(value AS BLOB)) <= 8192
        AND json_valid(value) AND json_type(value) IN ('object', 'array')),
    version INTEGER NOT NULL CHECK (version > 0),
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (namespace, key)
) STRICT;
CREATE TRIGGER world_data_limit BEFORE INSERT ON world_data
WHEN (SELECT count(*) FROM world_data WHERE namespace = NEW.namespace) >= 4096
BEGIN SELECT RAISE(ABORT, 'a world namespace holds at most 4096 keys'); END;
CREATE TRIGGER world_data_issued_insert BEFORE INSERT ON world_data
WHEN NEW.version IS NOT (SELECT last_version FROM world_data_namespaces
    WHERE namespace = NEW.namespace)
BEGIN SELECT RAISE(ABORT, 'a key takes the version its namespace issued'); END;
CREATE TRIGGER world_data_issued_update BEFORE UPDATE ON world_data
WHEN NEW.namespace IS NOT OLD.namespace OR NEW.key IS NOT OLD.key OR NEW.version <= OLD.version
    OR NEW.version IS NOT (SELECT last_version FROM world_data_namespaces
        WHERE namespace = NEW.namespace)
BEGIN SELECT RAISE(ABORT, 'a key takes the version its namespace issued'); END;

-- Append-only: every stored write or delete of a committed
-- `data.setShared`. `version` is the key's version after it: 0 for a
-- delete.
CREATE TABLE world_data_changes (
    change_id INTEGER PRIMARY KEY,
    key_id INTEGER NOT NULL UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    namespace TEXT NOT NULL,
    key TEXT NOT NULL,
    version INTEGER NOT NULL CHECK (version >= 0),
    at_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX world_data_changes_by_key ON world_data_changes (namespace, key);
CREATE TRIGGER world_data_changes_append_only BEFORE UPDATE ON world_data_changes
BEGIN SELECT RAISE(ABORT, 'world data changes are append-only'); END;
CREATE TRIGGER world_data_changes_kept BEFORE DELETE ON world_data_changes
BEGIN SELECT RAISE(ABORT, 'world data changes are kept'); END;

-- The rules of each configured type, applied with the policy revision that
-- set them. A type without a row (only `job`) has the defaults: 16
-- memberships and a primary.
CREATE TABLE group_types (
    group_type TEXT PRIMARY KEY CHECK (length(group_type) BETWEEN 1 AND 32
        AND group_type GLOB '[a-z]*' AND group_type NOT GLOB '*[^a-z0-9_]*'),
    max_memberships INTEGER NOT NULL CHECK (max_memberships BETWEEN 1 AND 16),
    primary_allowed INTEGER NOT NULL CHECK (primary_allowed IN (0, 1)),
    revision INTEGER NOT NULL REFERENCES group_policy_revisions (revision) ON DELETE RESTRICT
) STRICT;

ALTER TABLE group_definitions ADD COLUMN group_type TEXT NOT NULL DEFAULT 'job'
    CHECK (length(group_type) BETWEEN 1 AND 32
        AND group_type GLOB '[a-z]*' AND group_type NOT GLOB '*[^a-z0-9_]*');
ALTER TABLE group_definitions ADD COLUMN default_duty INTEGER NOT NULL DEFAULT 0
    CHECK (default_duty IN (0, 1));

CREATE TABLE character_primary_groups_v14 (
    character_id TEXT NOT NULL,
    group_type TEXT NOT NULL,
    group_id TEXT NOT NULL,
    PRIMARY KEY (character_id, group_type),
    UNIQUE (character_id, group_id),
    FOREIGN KEY (character_id, group_id) REFERENCES character_groups (character_id, group_id)
        ON DELETE RESTRICT ON UPDATE RESTRICT DEFERRABLE INITIALLY DEFERRED
) STRICT;

INSERT INTO character_primary_groups_v14 (character_id, group_type, group_id)
SELECT character_id, 'job', group_id FROM character_primary_groups;

DROP TABLE character_primary_groups;
ALTER TABLE character_primary_groups_v14 RENAME TO character_primary_groups;

-- A primary's type is its group's type now.
CREATE TRIGGER character_primary_groups_typed BEFORE INSERT ON character_primary_groups
WHEN NEW.group_type IS NOT (SELECT group_type FROM group_definitions WHERE group_id = NEW.group_id)
BEGIN SELECT RAISE(ABORT, 'a primary group takes its group''s type'); END;
CREATE TRIGGER character_primary_groups_retyped BEFORE UPDATE ON character_primary_groups
WHEN NEW.character_id IS NOT OLD.character_id
    OR NEW.group_type IS NOT (SELECT group_type FROM group_definitions WHERE group_id = NEW.group_id)
BEGIN SELECT RAISE(ABORT, 'a primary group takes its group''s type'); END;

-- Primaries replaced before this step: their latest journal entry set them
-- and no primary row holds them.
INSERT INTO audit_events (sequence, action, subject, at)
SELECT NULL, 'groups.policy', 'one primary per type', CAST(strftime('%s', 'now') AS INTEGER)
WHERE EXISTS (SELECT 1 FROM group_changes c WHERE c.change = 'primary_set'
    AND c.change_id = (SELECT max(x.change_id) FROM group_changes x
        WHERE x.character_id = c.character_id AND x.group_id = c.group_id
        AND x.change IN ('primary_set', 'primary_cleared'))
    AND NOT EXISTS (SELECT 1 FROM character_primary_groups p
        WHERE p.character_id = c.character_id AND p.group_id = c.group_id));

INSERT INTO group_changes (event_id, character_id, group_id, change, reason)
SELECT (SELECT max(event_id) FROM audit_events), c.character_id, c.group_id, 'primary_cleared',
    'replaced by another primary'
FROM group_changes c WHERE c.change = 'primary_set'
    AND c.change_id = (SELECT max(x.change_id) FROM group_changes x
        WHERE x.character_id = c.character_id AND x.group_id = c.group_id
        AND x.change IN ('primary_set', 'primary_cleared'))
    AND NOT EXISTS (SELECT 1 FROM character_primary_groups p
        WHERE p.character_id = c.character_id AND p.group_id = c.group_id)
ORDER BY c.change_id;
