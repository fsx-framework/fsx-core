-- SPDX-License-Identifier: GPL-3.0-only
-- identity extensions: profiles and public numbers, soft deletion,
-- playtime, the character data store, session state and bans. Its number is
-- `IDENTITY_EXT_MIGRATION` in migrate.rs, the only place that names it.
-- Applied migrations are immutable: change the schema with a new file.
--
-- Soft deletion. A deleted character keeps every row it owns, so money and
-- items stay journalled, and frees its slot: the account and slot are
-- unique among active characters only. SQLite cannot change a table's
-- CHECK or a unique constraint in place, so `characters` is rebuilt by its
-- documented procedure: the runner applies this step with foreign key
-- enforcement off and requires an empty `foreign_key_check` before commit.
-- Every row and ID is copied unchanged; every other table refers to
-- characters by ID, and no trigger body names the table, so every
-- reference holds. Its two triggers are recreated.
--
-- Profiles and numbers are written once and never change. Playtime only
-- grows. A data store key's version comes from one counter per character
-- and namespace, so a deleted key written again never reuses a version;
-- `data_changes` journals every write for the reconcile. A ban names an
-- account and is made either by a committed receipt or by an operator,
-- and lifted at most once the same way.

CREATE TABLE characters_e1 (
    character_id TEXT PRIMARY KEY CHECK (length(character_id) BETWEEN 1 AND 64),
    account_id TEXT NOT NULL REFERENCES accounts (account_id) ON DELETE RESTRICT,
    slot INTEGER NOT NULL CHECK (slot BETWEEN 1 AND 4),
    display_name TEXT NOT NULL CHECK (length(display_name) BETWEEN 1 AND 48),
    status TEXT NOT NULL CHECK (status IN ('active', 'deleted')),
    created_at INTEGER NOT NULL,
    deleted_at INTEGER,
    CHECK ((status = 'deleted') = (deleted_at IS NOT NULL))
) STRICT;

INSERT INTO characters_e1 (character_id, account_id, slot, display_name, status, created_at)
SELECT character_id, account_id, slot, display_name, status, created_at FROM characters;

DROP TABLE characters;
ALTER TABLE characters_e1 RENAME TO characters;

CREATE UNIQUE INDEX characters_active_slot ON characters (account_id, slot)
    WHERE status = 'active';
CREATE INDEX characters_by_account ON characters (account_id);

CREATE TRIGGER characters_owner_fixed
BEFORE UPDATE OF account_id, character_id, display_name, created_at ON characters
BEGIN SELECT RAISE(ABORT, 'character ownership is fixed'); END;
CREATE TRIGGER characters_kept BEFORE DELETE ON characters
BEGIN SELECT RAISE(ABORT, 'characters are kept'); END;

-- Written once, by creation or `character.setProfile`.
CREATE TABLE character_profiles (
    character_id TEXT PRIMARY KEY REFERENCES characters (character_id) ON DELETE RESTRICT,
    first_name TEXT NOT NULL CHECK (length(first_name) BETWEEN 1 AND 32),
    last_name TEXT NOT NULL CHECK (length(last_name) BETWEEN 1 AND 32),
    birth_date TEXT NOT NULL CHECK (birth_date GLOB
        '[0-9][0-9][0-9][0-9]-[0-1][0-9]-[0-3][0-9]'),
    gender TEXT NOT NULL CHECK (gender IN ('male', 'female', 'nonbinary')),
    nationality TEXT CHECK (nationality IS NULL OR length(nationality) BETWEEN 1 AND 48),
    height_cm INTEGER CHECK (height_cm IS NULL OR height_cm BETWEEN 120 AND 220),
    set_at INTEGER NOT NULL
) STRICT;
CREATE TRIGGER character_profiles_fixed BEFORE UPDATE ON character_profiles
BEGIN SELECT RAISE(ABORT, 'a profile is written once'); END;
CREATE TRIGGER character_profiles_kept BEFORE DELETE ON character_profiles
BEGIN SELECT RAISE(ABORT, 'profiles are kept'); END;

-- One number per character and kind, unique per kind, never reused.
CREATE TABLE character_numbers (
    kind TEXT NOT NULL CHECK (length(kind) BETWEEN 1 AND 32
        AND kind GLOB '[a-z]*' AND kind NOT GLOB '*[^a-z0-9_]*'),
    value TEXT NOT NULL CHECK (length(value) BETWEEN 8 AND 16 AND value NOT GLOB '*[^!-~]*'),
    character_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    issued_at INTEGER NOT NULL,
    PRIMARY KEY (kind, value),
    UNIQUE (character_id, kind)
) STRICT;
CREATE TRIGGER character_numbers_fixed BEFORE UPDATE ON character_numbers
BEGIN SELECT RAISE(ABORT, 'a public number is fixed'); END;
CREATE TRIGGER character_numbers_kept BEFORE DELETE ON character_numbers
BEGIN SELECT RAISE(ABORT, 'public numbers are kept'); END;

-- Selected time stored so far; `selected_since_ms` is set while it runs.
CREATE TABLE character_playtime (
    character_id TEXT PRIMARY KEY REFERENCES characters (character_id) ON DELETE RESTRICT,
    playtime_ms INTEGER NOT NULL CHECK (playtime_ms >= 0),
    selected_since_ms INTEGER CHECK (selected_since_ms IS NULL OR selected_since_ms >= 0),
    last_played_at_ms INTEGER CHECK (last_played_at_ms IS NULL OR last_played_at_ms >= 0)
) STRICT;
CREATE INDEX character_playtime_running ON character_playtime (character_id)
    WHERE selected_since_ms IS NOT NULL;
CREATE TRIGGER character_playtime_grows BEFORE UPDATE ON character_playtime
WHEN NEW.playtime_ms < OLD.playtime_ms OR NEW.character_id IS NOT OLD.character_id
BEGIN SELECT RAISE(ABORT, 'playtime only grows'); END;
CREATE TRIGGER character_playtime_kept BEFORE DELETE ON character_playtime
BEGIN SELECT RAISE(ABORT, 'playtime is kept'); END;

-- The last version issued per character and namespace: it advances by one
-- per stored write and never goes back.
CREATE TABLE character_data_namespaces (
    character_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    namespace TEXT NOT NULL CHECK (length(namespace) BETWEEN 1 AND 64
        AND namespace NOT GLOB '*[^A-Za-z0-9_-]*'),
    last_version INTEGER NOT NULL CHECK (last_version >= 0),
    PRIMARY KEY (character_id, namespace)
) STRICT;
CREATE TRIGGER character_data_namespaces_step BEFORE UPDATE ON character_data_namespaces
WHEN NEW.last_version IS NOT OLD.last_version + 1
    OR NEW.character_id IS NOT OLD.character_id OR NEW.namespace IS NOT OLD.namespace
BEGIN SELECT RAISE(ABORT, 'a namespace version advances by one'); END;
CREATE TRIGGER character_data_namespaces_kept BEFORE DELETE ON character_data_namespaces
BEGIN SELECT RAISE(ABORT, 'namespace versions are kept'); END;

-- Live keys: a JSON object or array of at most 8 KiB, at most 64 keys per
-- namespace, each at the version its namespace issued for its last write.
CREATE TABLE character_data (
    character_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    namespace TEXT NOT NULL,
    key TEXT NOT NULL CHECK (length(key) BETWEEN 1 AND 64 AND key NOT GLOB '*[^a-z0-9._-]*'),
    value TEXT NOT NULL CHECK (length(CAST(value AS BLOB)) <= 8192
        AND json_valid(value) AND json_type(value) IN ('object', 'array')),
    version INTEGER NOT NULL CHECK (version > 0),
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (character_id, namespace, key),
    FOREIGN KEY (character_id, namespace)
        REFERENCES character_data_namespaces (character_id, namespace) ON DELETE RESTRICT
) STRICT;
CREATE TRIGGER character_data_limit BEFORE INSERT ON character_data
WHEN (SELECT count(*) FROM character_data
    WHERE character_id = NEW.character_id AND namespace = NEW.namespace) >= 64
BEGIN SELECT RAISE(ABORT, 'a namespace holds at most 64 keys'); END;
CREATE TRIGGER character_data_issued_insert BEFORE INSERT ON character_data
WHEN NEW.version IS NOT (SELECT last_version FROM character_data_namespaces
    WHERE character_id = NEW.character_id AND namespace = NEW.namespace)
BEGIN SELECT RAISE(ABORT, 'a key takes the version its namespace issued'); END;
CREATE TRIGGER character_data_issued_update BEFORE UPDATE ON character_data
WHEN NEW.character_id IS NOT OLD.character_id OR NEW.namespace IS NOT OLD.namespace
    OR NEW.key IS NOT OLD.key OR NEW.version <= OLD.version
    OR NEW.version IS NOT (SELECT last_version FROM character_data_namespaces
        WHERE character_id = NEW.character_id AND namespace = NEW.namespace)
BEGIN SELECT RAISE(ABORT, 'a key takes the version its namespace issued'); END;

-- Append-only: every stored write or delete of a committed `data.set`.
-- `version` is the key's version after it: 0 for a delete.
CREATE TABLE data_changes (
    change_id INTEGER PRIMARY KEY,
    key_id INTEGER NOT NULL UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    character_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    namespace TEXT NOT NULL,
    key TEXT NOT NULL,
    version INTEGER NOT NULL CHECK (version >= 0),
    at_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX data_changes_by_key ON data_changes (character_id, namespace, key);
CREATE TRIGGER data_changes_append_only BEFORE UPDATE ON data_changes
BEGIN SELECT RAISE(ABORT, 'data changes are append-only'); END;
CREATE TRIGGER data_changes_kept BEFORE DELETE ON data_changes
BEGIN SELECT RAISE(ABORT, 'data changes are kept'); END;

-- Where a character was, in centimetres and hundredths of a degree, and
-- whether it is dead or in last stand. `saved_at_ms` is the last accepted
-- `session.save`.
CREATE TABLE character_sessions (
    character_id TEXT PRIMARY KEY REFERENCES characters (character_id) ON DELETE RESTRICT,
    pos_x INTEGER CHECK (pos_x IS NULL OR pos_x BETWEEN -2000000 AND 2000000),
    pos_y INTEGER CHECK (pos_y IS NULL OR pos_y BETWEEN -2000000 AND 2000000),
    pos_z INTEGER CHECK (pos_z IS NULL OR pos_z BETWEEN -2000000 AND 2000000),
    heading INTEGER CHECK (heading IS NULL OR heading BETWEEN 0 AND 36000),
    bucket INTEGER CHECK (bucket IS NULL OR bucket BETWEEN 0 AND 2147483647),
    health INTEGER CHECK (health IS NULL OR health BETWEEN 0 AND 1000),
    armour INTEGER CHECK (armour IS NULL OR armour BETWEEN 0 AND 1000),
    dead INTEGER NOT NULL CHECK (dead IN (0, 1)),
    last_stand INTEGER NOT NULL CHECK (last_stand IN (0, 1)),
    updated_at_ms INTEGER NOT NULL,
    saved_at_ms INTEGER,
    CHECK ((pos_x IS NULL) = (pos_y IS NULL) AND (pos_x IS NULL) = (pos_z IS NULL)
        AND (pos_x IS NULL) = (heading IS NULL))
) STRICT;
CREATE TRIGGER character_sessions_kept BEFORE DELETE ON character_sessions
BEGIN SELECT RAISE(ABORT, 'session state is kept'); END;

-- Bans of accounts: made by a committed receipt (`key_id`) or an
-- operator, lifted at most once the same way. Only the lifting changes.
CREATE TABLE bans (
    ban_id TEXT PRIMARY KEY CHECK (length(ban_id) = 20 AND ban_id GLOB 'ban_*'
        AND substr(ban_id, 5) NOT GLOB '*[^0-9a-f]*'),
    account_id TEXT NOT NULL REFERENCES accounts (account_id) ON DELETE RESTRICT,
    reason TEXT NOT NULL CHECK (length(reason) BETWEEN 1 AND 120),
    created_at_ms INTEGER NOT NULL,
    until_ms INTEGER CHECK (until_ms IS NULL OR until_ms > created_at_ms),
    key_id INTEGER UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    operator TEXT CHECK (operator IS NULL OR (length(operator) BETWEEN 1 AND 32
        AND operator GLOB '[a-z]*' AND operator GLOB '*[a-z0-9]'
        AND operator NOT GLOB '*[^a-z0-9._-]*')),
    revoked_at_ms INTEGER,
    revoke_reason TEXT CHECK (revoke_reason IS NULL OR length(revoke_reason) BETWEEN 1 AND 120),
    revoke_key_id INTEGER UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    revoke_operator TEXT CHECK (revoke_operator IS NULL OR (length(revoke_operator) BETWEEN 1 AND 32
        AND revoke_operator GLOB '[a-z]*' AND revoke_operator GLOB '*[a-z0-9]'
        AND revoke_operator NOT GLOB '*[^a-z0-9._-]*')),
    CHECK ((key_id IS NULL) <> (operator IS NULL)),
    CHECK ((revoked_at_ms IS NULL) = (revoke_reason IS NULL)),
    CHECK ((revoked_at_ms IS NULL AND revoke_key_id IS NULL AND revoke_operator IS NULL)
        OR (revoked_at_ms IS NOT NULL AND ((revoke_key_id IS NULL) <> (revoke_operator IS NULL))))
) STRICT;
CREATE INDEX bans_by_account ON bans (account_id, created_at_ms);
CREATE INDEX bans_newest_first ON bans (created_at_ms, ban_id);
CREATE TRIGGER bans_fixed
BEFORE UPDATE OF ban_id, account_id, reason, created_at_ms, until_ms, key_id, operator ON bans
BEGIN SELECT RAISE(ABORT, 'a ban is fixed; only lifting it changes it'); END;
CREATE TRIGGER bans_lifted_once BEFORE UPDATE ON bans
WHEN OLD.revoked_at_ms IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'a ban is lifted at most once'); END;
CREATE TRIGGER bans_kept BEFORE DELETE ON bans
BEGIN SELECT RAISE(ABORT, 'bans are kept'); END;

-- The offline identity commands name their operator, as the grants of
-- migration 8 do.
CREATE TRIGGER audit_events_identity_operator_named BEFORE INSERT ON audit_events
WHEN NEW.operator IS NULL AND NEW.action IN
    ('character.restored', 'moderation.ban.offline', 'moderation.unban.offline')
BEGIN SELECT RAISE(ABORT, 'an offline identity command names its operator'); END;
