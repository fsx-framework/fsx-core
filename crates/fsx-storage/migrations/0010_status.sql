-- SPDX-License-Identifier: GPL-3.0-only
-- status: per-character needs such as hunger and thirst. Its number is
-- `STATUS_MIGRATION` in migrate.rs, the only place that names it. Applied
-- migrations are immutable: change the schema with a new file.
--
-- Values are integers in thousandths of a point. Decay is never written by
-- a timer: a stored value, the millisecond it was stored at and whether the
-- character is selected derive the value at any later moment. Selecting a
-- character resumes decay from the stored value; logout, a dropped session,
-- a stopping core and startup after a crash store the derived value and
-- stop it. A status removed from the configuration is retired: its
-- definition and values are kept and no longer projected.
--
-- `status_changes` journals every value an operation changed, so a
-- reconcile can tie each change to its committed receipt and check the
-- clamped arithmetic against the definition version it used.

CREATE TABLE status_definitions (
    status_id TEXT PRIMARY KEY CHECK (length(status_id) BETWEEN 1 AND 48
        AND status_id GLOB '[a-z]*' AND status_id NOT GLOB '*[^a-z0-9._-]*'),
    version INTEGER NOT NULL CHECK (version > 0),
    label TEXT NOT NULL CHECK (length(label) BETWEEN 1 AND 48),
    max_points INTEGER NOT NULL CHECK (max_points BETWEEN 1 AND 1000),
    start_points INTEGER NOT NULL CHECK (start_points BETWEEN 0 AND max_points),
    decay_per_hour INTEGER NOT NULL CHECK (decay_per_hour BETWEEN 0 AND max_points),
    defined_at INTEGER NOT NULL,
    -- Set while the status is absent from the configuration.
    retired_at INTEGER
) STRICT;

-- Every version of every definition, written by the triggers below.
CREATE TABLE status_definition_versions (
    status_id TEXT NOT NULL REFERENCES status_definitions (status_id) ON DELETE RESTRICT,
    version INTEGER NOT NULL CHECK (version > 0),
    label TEXT NOT NULL,
    max_points INTEGER NOT NULL,
    start_points INTEGER NOT NULL,
    decay_per_hour INTEGER NOT NULL,
    defined_at INTEGER NOT NULL,
    PRIMARY KEY (status_id, version)
) STRICT;

-- One value per character and status. `selected` is 1 while decay runs.
CREATE TABLE character_status (
    character_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    status_id TEXT NOT NULL REFERENCES status_definitions (status_id) ON DELETE RESTRICT,
    value_milli INTEGER NOT NULL CHECK (value_milli BETWEEN 0 AND 1000000),
    as_of_ms INTEGER NOT NULL CHECK (as_of_ms >= 0),
    selected INTEGER NOT NULL CHECK (selected IN (0, 1)),
    PRIMARY KEY (character_id, status_id)
) STRICT;
CREATE INDEX character_status_by_status ON character_status (status_id);
CREATE INDEX character_status_selected ON character_status (character_id) WHERE selected = 1;

-- Append-only. One row per status an operation changed: `key_id` links the
-- permanent scoped operation key. `before_milli` is the value derived at
-- `at_ms`, `after_milli` the stored result: `before + delta` clamped to 0
-- and the maximum of `definition_version`.
CREATE TABLE status_changes (
    change_id INTEGER PRIMARY KEY,
    key_id INTEGER NOT NULL REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    character_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    status_id TEXT NOT NULL REFERENCES status_definitions (status_id) ON DELETE RESTRICT,
    definition_version INTEGER NOT NULL,
    delta_milli INTEGER NOT NULL CHECK (delta_milli BETWEEN -1000000 AND 1000000),
    before_milli INTEGER NOT NULL CHECK (before_milli BETWEEN 0 AND 1000000),
    after_milli INTEGER NOT NULL CHECK (after_milli BETWEEN 0 AND 1000000),
    reason TEXT NOT NULL CHECK (length(reason) BETWEEN 1 AND 48),
    at_ms INTEGER NOT NULL CHECK (at_ms >= 0),
    UNIQUE (key_id, status_id),
    FOREIGN KEY (status_id, definition_version)
        REFERENCES status_definition_versions (status_id, version) ON DELETE RESTRICT
) STRICT;
CREATE INDEX status_changes_by_character ON status_changes (character_id, status_id);

-- Definitions: a change advances the version by one and is recorded;
-- retiring or restoring alone keeps the version; no deletion.
CREATE TRIGGER status_definitions_versioned BEFORE UPDATE ON status_definitions
WHEN NEW.status_id IS NOT OLD.status_id
    OR (NEW.version IS NOT OLD.version AND NEW.version IS NOT OLD.version + 1)
    OR ((NEW.label IS NOT OLD.label OR NEW.max_points IS NOT OLD.max_points
        OR NEW.start_points IS NOT OLD.start_points OR NEW.decay_per_hour IS NOT OLD.decay_per_hour
        OR NEW.defined_at IS NOT OLD.defined_at) AND NEW.version IS NOT OLD.version + 1)
BEGIN SELECT RAISE(ABORT, 'a status definition change advances its version by one'); END;
CREATE TRIGGER status_definitions_values_fit BEFORE UPDATE OF max_points ON status_definitions
WHEN EXISTS (SELECT 1 FROM character_status
    WHERE status_id = NEW.status_id AND value_milli > NEW.max_points * 1000)
BEGIN SELECT RAISE(ABORT, 'stored values exceed the new maximum; clamp them first'); END;
CREATE TRIGGER status_definitions_kept BEFORE DELETE ON status_definitions
BEGIN SELECT RAISE(ABORT, 'status definitions are kept'); END;
CREATE TRIGGER status_definitions_record_insert AFTER INSERT ON status_definitions
BEGIN
    INSERT INTO status_definition_versions
        (status_id, version, label, max_points, start_points, decay_per_hour, defined_at)
    VALUES (NEW.status_id, NEW.version, NEW.label, NEW.max_points, NEW.start_points,
        NEW.decay_per_hour, NEW.defined_at);
END;
CREATE TRIGGER status_definitions_record_update AFTER UPDATE ON status_definitions
WHEN NEW.version IS NOT OLD.version
BEGIN
    INSERT INTO status_definition_versions
        (status_id, version, label, max_points, start_points, decay_per_hour, defined_at)
    VALUES (NEW.status_id, NEW.version, NEW.label, NEW.max_points, NEW.start_points,
        NEW.decay_per_hour, NEW.defined_at);
END;
CREATE TRIGGER status_definition_versions_immutable BEFORE UPDATE ON status_definition_versions
BEGIN SELECT RAISE(ABORT, 'status definition versions are immutable'); END;
CREATE TRIGGER status_definition_versions_kept BEFORE DELETE ON status_definition_versions
BEGIN SELECT RAISE(ABORT, 'status definition versions are kept'); END;

-- Values stay within their definition's maximum, keep their key and are
-- never deleted.
CREATE TRIGGER character_status_fit_insert BEFORE INSERT ON character_status
WHEN NEW.value_milli > (SELECT max_points * 1000 FROM status_definitions
    WHERE status_id = NEW.status_id)
BEGIN SELECT RAISE(ABORT, 'a status value exceeds its maximum'); END;
CREATE TRIGGER character_status_fit_update BEFORE UPDATE ON character_status
WHEN NEW.character_id IS NOT OLD.character_id OR NEW.status_id IS NOT OLD.status_id
    OR NEW.value_milli > (SELECT max_points * 1000 FROM status_definitions
        WHERE status_id = NEW.status_id)
BEGIN SELECT RAISE(ABORT, 'a status value keeps its key and stays within its maximum'); END;
CREATE TRIGGER character_status_kept BEFORE DELETE ON character_status
BEGIN SELECT RAISE(ABORT, 'status values are kept'); END;

CREATE TRIGGER status_changes_append_only BEFORE UPDATE ON status_changes
BEGIN SELECT RAISE(ABORT, 'status changes are append-only'); END;
CREATE TRIGGER status_changes_kept BEFORE DELETE ON status_changes
BEGIN SELECT RAISE(ABORT, 'status changes are kept'); END;
