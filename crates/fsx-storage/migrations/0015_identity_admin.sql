-- SPDX-License-Identifier: GPL-3.0-only
-- identity administration: licences, anti-cheat bans with evidence,
-- hardware-token ban matching, character admin (rename, hide, slots per
-- account), the first-load flag, account references and account data. Its
-- number is `IDENTITY_ADMIN_MIGRATION` in migrate.rs, the only place that
-- names it. Applied migrations are immutable: change the schema with a new
-- file.
--
-- Characters. A slot may now go up to the hard cap of 16 (an account's
-- own number, 4 by default, decides at creation); a character may be
-- hidden for good (`status = 'hidden'`, never restored, never listed,
-- its ledgers kept); it may be renamed through a journalled rename; and
-- `loaded` tells whether it was ever selected (the `isNew` flag).
-- SQLite cannot change a table's CHECK in place, so `characters` is
-- rebuilt by its documented procedure, as migration 11 did: the runner
-- applies this step with foreign key enforcement off and requires an
-- empty `foreign_key_check` before commit. Every row and ID is copied
-- unchanged and every existing character counts as loaded; no trigger
-- body of another table names `characters`. Its triggers are recreated,
-- with the name no longer fixed.
--
-- World keys. Two random 32-byte keys per world, made here and never
-- changed: `account_ref` makes the redacted account reference (an HMAC of
-- the account ID) and `token` keys the stored token digests, so a stored
-- digest matches nothing in another world's database.
--
-- Licences, account slots, renames and hides are journalled; each current
-- row must equal its journal's latest entry, which triggers enforce and
-- the reconcile checks.

CREATE TABLE characters_e11 (
    character_id TEXT PRIMARY KEY CHECK (length(character_id) BETWEEN 1 AND 64),
    account_id TEXT NOT NULL REFERENCES accounts (account_id) ON DELETE RESTRICT,
    slot INTEGER NOT NULL CHECK (slot BETWEEN 1 AND 16),
    display_name TEXT NOT NULL CHECK (length(display_name) BETWEEN 1 AND 48),
    status TEXT NOT NULL CHECK (status IN ('active', 'deleted', 'hidden')),
    created_at INTEGER NOT NULL,
    deleted_at INTEGER,
    loaded INTEGER NOT NULL DEFAULT 0 CHECK (loaded IN (0, 1)),
    CHECK ((status = 'active') = (deleted_at IS NULL))
) STRICT;

INSERT INTO characters_e11
    (character_id, account_id, slot, display_name, status, created_at, deleted_at, loaded)
SELECT character_id, account_id, slot, display_name, status, created_at, deleted_at, 1
FROM characters;

DROP TABLE characters;
ALTER TABLE characters_e11 RENAME TO characters;

CREATE UNIQUE INDEX characters_active_slot ON characters (account_id, slot)
    WHERE status = 'active';
CREATE INDEX characters_by_account ON characters (account_id);

CREATE TRIGGER characters_owner_fixed
BEFORE UPDATE OF account_id, character_id, created_at ON characters
BEGIN SELECT RAISE(ABORT, 'character ownership is fixed'); END;
CREATE TRIGGER characters_kept BEFORE DELETE ON characters
BEGIN SELECT RAISE(ABORT, 'characters are kept'); END;
CREATE TRIGGER characters_hidden_final BEFORE UPDATE ON characters
WHEN OLD.status = 'hidden'
    AND (NEW.status IS NOT 'hidden' OR NEW.display_name IS NOT OLD.display_name)
BEGIN SELECT RAISE(ABORT, 'a hidden character stays hidden'); END;
CREATE TRIGGER characters_loaded_once BEFORE UPDATE OF loaded ON characters
WHEN OLD.loaded = 1 AND NEW.loaded IS NOT 1
BEGIN SELECT RAISE(ABORT, 'a loaded character stays loaded'); END;

-- Renames: by a committed receipt (`key_id`) or an operator, each with
-- its reason. A profiled character's first and last name may change with
-- its display name.
CREATE TABLE character_renames (
    rename_id INTEGER PRIMARY KEY,
    character_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    old_name TEXT NOT NULL,
    new_name TEXT NOT NULL CHECK (length(new_name) BETWEEN 1 AND 48),
    new_first TEXT CHECK (new_first IS NULL OR length(new_first) BETWEEN 1 AND 32),
    new_last TEXT CHECK (new_last IS NULL OR length(new_last) BETWEEN 1 AND 32),
    reason TEXT NOT NULL CHECK (length(reason) BETWEEN 1 AND 48),
    key_id INTEGER UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    operator TEXT CHECK (operator IS NULL OR (length(operator) BETWEEN 1 AND 32
        AND operator GLOB '[a-z]*' AND operator NOT GLOB '*[^a-z0-9._-]*')),
    at_ms INTEGER NOT NULL,
    CHECK ((key_id IS NULL) <> (operator IS NULL)),
    CHECK ((new_first IS NULL) = (new_last IS NULL))
) STRICT;
CREATE INDEX character_renames_by_character ON character_renames (character_id, rename_id);
CREATE TRIGGER character_renames_append_only BEFORE UPDATE ON character_renames
BEGIN SELECT RAISE(ABORT, 'renames are append-only'); END;
CREATE TRIGGER character_renames_kept BEFORE DELETE ON character_renames
BEGIN SELECT RAISE(ABORT, 'renames are kept'); END;

CREATE TRIGGER characters_renamed BEFORE UPDATE OF display_name ON characters
WHEN NEW.display_name IS NOT OLD.display_name AND NEW.display_name IS NOT
    (SELECT new_name FROM character_renames WHERE character_id = NEW.character_id
     ORDER BY rename_id DESC LIMIT 1)
BEGIN SELECT RAISE(ABORT, 'a rename is journalled first'); END;

-- A profile is still written once, except its names by a journalled
-- rename.
DROP TRIGGER character_profiles_fixed;
CREATE TRIGGER character_profiles_fixed BEFORE UPDATE ON character_profiles
WHEN NEW.character_id IS NOT OLD.character_id OR NEW.birth_date IS NOT OLD.birth_date
    OR NEW.gender IS NOT OLD.gender OR NEW.nationality IS NOT OLD.nationality
    OR NEW.height_cm IS NOT OLD.height_cm OR NEW.set_at IS NOT OLD.set_at
    OR NEW.first_name IS NOT (SELECT new_first FROM character_renames
        WHERE character_id = NEW.character_id ORDER BY rename_id DESC LIMIT 1)
    OR NEW.last_name IS NOT (SELECT new_last FROM character_renames
        WHERE character_id = NEW.character_id ORDER BY rename_id DESC LIMIT 1)
BEGIN SELECT RAISE(ABORT, 'a profile is written once; names change by a rename'); END;

-- Hides: at most one per character, by a receipt or an operator.
CREATE TABLE character_hides (
    character_id TEXT PRIMARY KEY REFERENCES characters (character_id) ON DELETE RESTRICT,
    reason TEXT NOT NULL CHECK (length(reason) BETWEEN 1 AND 48),
    key_id INTEGER UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    operator TEXT CHECK (operator IS NULL OR (length(operator) BETWEEN 1 AND 32
        AND operator GLOB '[a-z]*' AND operator NOT GLOB '*[^a-z0-9._-]*')),
    at_ms INTEGER NOT NULL,
    CHECK ((key_id IS NULL) <> (operator IS NULL))
) STRICT;
CREATE TRIGGER character_hides_fixed BEFORE UPDATE ON character_hides
BEGIN SELECT RAISE(ABORT, 'a hide is fixed'); END;
CREATE TRIGGER character_hides_kept BEFORE DELETE ON character_hides
BEGIN SELECT RAISE(ABORT, 'hides are kept'); END;
CREATE TRIGGER characters_hide_journalled BEFORE UPDATE OF status ON characters
WHEN NEW.status = 'hidden' AND OLD.status IS NOT 'hidden'
    AND NOT EXISTS (SELECT 1 FROM character_hides WHERE character_id = NEW.character_id)
BEGIN SELECT RAISE(ABORT, 'a hide is journalled first'); END;

-- Per-account slots: absent means 4. Each value is its journal's latest.
CREATE TABLE account_slot_changes (
    change_id INTEGER PRIMARY KEY,
    account_id TEXT NOT NULL REFERENCES accounts (account_id) ON DELETE RESTRICT,
    slots INTEGER NOT NULL CHECK (slots BETWEEN 1 AND 16),
    reason TEXT NOT NULL CHECK (length(reason) BETWEEN 1 AND 48),
    key_id INTEGER UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    operator TEXT CHECK (operator IS NULL OR (length(operator) BETWEEN 1 AND 32
        AND operator GLOB '[a-z]*' AND operator NOT GLOB '*[^a-z0-9._-]*')),
    at_ms INTEGER NOT NULL,
    CHECK ((key_id IS NULL) <> (operator IS NULL))
) STRICT;
CREATE INDEX account_slot_changes_by_account ON account_slot_changes (account_id, change_id);
CREATE TRIGGER account_slot_changes_append_only BEFORE UPDATE ON account_slot_changes
BEGIN SELECT RAISE(ABORT, 'slot changes are append-only'); END;
CREATE TRIGGER account_slot_changes_kept BEFORE DELETE ON account_slot_changes
BEGIN SELECT RAISE(ABORT, 'slot changes are kept'); END;

CREATE TABLE account_slots (
    account_id TEXT PRIMARY KEY REFERENCES accounts (account_id) ON DELETE RESTRICT,
    slots INTEGER NOT NULL CHECK (slots BETWEEN 1 AND 16)
) STRICT;
CREATE TRIGGER account_slots_journalled_insert BEFORE INSERT ON account_slots
WHEN NEW.slots IS NOT (SELECT slots FROM account_slot_changes
    WHERE account_id = NEW.account_id ORDER BY change_id DESC LIMIT 1)
BEGIN SELECT RAISE(ABORT, 'account slots follow their journal'); END;
CREATE TRIGGER account_slots_journalled_update BEFORE UPDATE ON account_slots
WHEN NEW.account_id IS NOT OLD.account_id OR NEW.slots IS NOT (SELECT slots
    FROM account_slot_changes WHERE account_id = NEW.account_id ORDER BY change_id DESC LIMIT 1)
BEGIN SELECT RAISE(ABORT, 'account slots follow their journal'); END;
CREATE TRIGGER account_slots_kept BEFORE DELETE ON account_slots
BEGIN SELECT RAISE(ABORT, 'account slots are kept'); END;

-- Licences: one row per character and licence, at its journal's latest
-- version. Times are Unix milliseconds.
CREATE TABLE license_changes (
    change_id INTEGER PRIMARY KEY,
    key_id INTEGER NOT NULL UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    character_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    license_id TEXT NOT NULL CHECK (length(license_id) BETWEEN 1 AND 32
        AND license_id GLOB '[a-z]*' AND license_id NOT GLOB '*[^a-z0-9_]*'),
    change TEXT NOT NULL CHECK (change IN ('issued', 'suspended', 'revoked')),
    status TEXT NOT NULL CHECK (status IN ('active', 'suspended', 'revoked')),
    version INTEGER NOT NULL CHECK (version > 0),
    issued_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER,
    suspended_until_ms INTEGER,
    reason TEXT NOT NULL CHECK (length(reason) BETWEEN 1 AND 48),
    at_ms INTEGER NOT NULL,
    UNIQUE (character_id, license_id, version)
) STRICT;
CREATE TRIGGER license_changes_append_only BEFORE UPDATE ON license_changes
BEGIN SELECT RAISE(ABORT, 'licence changes are append-only'); END;
CREATE TRIGGER license_changes_kept BEFORE DELETE ON license_changes
BEGIN SELECT RAISE(ABORT, 'licence changes are kept'); END;

CREATE TABLE character_licenses (
    character_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    license_id TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('active', 'suspended', 'revoked')),
    issued_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER CHECK (expires_at_ms IS NULL OR expires_at_ms > issued_at_ms),
    suspended_until_ms INTEGER
        CHECK (suspended_until_ms IS NULL OR suspended_until_ms > issued_at_ms),
    version INTEGER NOT NULL CHECK (version > 0),
    PRIMARY KEY (character_id, license_id),
    CHECK ((status = 'suspended') = (suspended_until_ms IS NOT NULL))
) STRICT;
CREATE TRIGGER character_licenses_journalled_insert BEFORE INSERT ON character_licenses
WHEN NEW.version IS NOT 1 OR NOT EXISTS (SELECT 1 FROM license_changes
    WHERE character_id = NEW.character_id AND license_id = NEW.license_id AND version = 1
    AND status = NEW.status)
BEGIN SELECT RAISE(ABORT, 'a licence follows its journal'); END;
CREATE TRIGGER character_licenses_journalled_update BEFORE UPDATE ON character_licenses
WHEN NEW.character_id IS NOT OLD.character_id OR NEW.license_id IS NOT OLD.license_id
    OR NEW.version IS NOT OLD.version + 1 OR NOT EXISTS (SELECT 1 FROM license_changes
        WHERE character_id = NEW.character_id AND license_id = NEW.license_id
        AND version = NEW.version AND status = NEW.status)
BEGIN SELECT RAISE(ABORT, 'a licence follows its journal'); END;
CREATE TRIGGER character_licenses_kept BEFORE DELETE ON character_licenses
BEGIN SELECT RAISE(ABORT, 'licences are kept'); END;

CREATE TABLE world_keys (
    name TEXT PRIMARY KEY CHECK (name IN ('account_ref', 'token')),
    key BLOB NOT NULL CHECK (length(key) = 32)
) STRICT;
INSERT INTO world_keys (name, key) VALUES ('account_ref', randomblob(32)), ('token', randomblob(32));
CREATE TRIGGER world_keys_fixed BEFORE UPDATE ON world_keys
BEGIN SELECT RAISE(ABORT, 'world keys are fixed'); END;
CREATE TRIGGER world_keys_kept BEFORE DELETE ON world_keys
BEGIN SELECT RAISE(ABORT, 'world keys are kept'); END;

-- Keyed token digests seen with each account: the 16 most recently seen.
CREATE TABLE account_tokens (
    account_id TEXT NOT NULL REFERENCES accounts (account_id) ON DELETE RESTRICT,
    digest TEXT NOT NULL CHECK (length(digest) = 64 AND digest NOT GLOB '*[^0-9a-f]*'),
    first_seen_ms INTEGER NOT NULL,
    last_seen_ms INTEGER NOT NULL CHECK (last_seen_ms >= first_seen_ms),
    PRIMARY KEY (account_id, digest)
) STRICT;
CREATE INDEX account_tokens_by_seen ON account_tokens (account_id, last_seen_ms);

-- The account's digests when it was banned, never changed: a connection
-- presenting one meets that ban while it is in force.
CREATE TABLE ban_tokens (
    ban_id TEXT NOT NULL REFERENCES bans (ban_id) ON DELETE RESTRICT,
    digest TEXT NOT NULL CHECK (length(digest) = 64 AND digest NOT GLOB '*[^0-9a-f]*'),
    PRIMARY KEY (ban_id, digest)
) STRICT;
CREATE INDEX ban_tokens_by_digest ON ban_tokens (digest);
CREATE TRIGGER ban_tokens_fixed BEFORE UPDATE ON ban_tokens
BEGIN SELECT RAISE(ABORT, 'ban tokens are fixed'); END;
CREATE TRIGGER ban_tokens_kept BEFORE DELETE ON ban_tokens
BEGIN SELECT RAISE(ABORT, 'ban tokens are kept'); END;

-- An anti-cheat ban's evidence (`moderation.banAny`).
CREATE TABLE ban_evidence (
    ban_id TEXT PRIMARY KEY REFERENCES bans (ban_id) ON DELETE RESTRICT,
    evidence TEXT NOT NULL CHECK (length(evidence) BETWEEN 1 AND 512)
) STRICT;
CREATE TRIGGER ban_evidence_fixed BEFORE UPDATE ON ban_evidence
BEGIN SELECT RAISE(ABORT, 'ban evidence is fixed'); END;
CREATE TRIGGER ban_evidence_kept BEFORE DELETE ON ban_evidence
BEGIN SELECT RAISE(ABORT, 'ban evidence is kept'); END;

-- Account data: a namespace per resource and account, as the character
-- data store of migration 11 (64 keys of at most 8 KiB, one version
-- counter per namespace, every write journalled).
CREATE TABLE account_data_namespaces (
    account_id TEXT NOT NULL REFERENCES accounts (account_id) ON DELETE RESTRICT,
    namespace TEXT NOT NULL CHECK (length(namespace) BETWEEN 1 AND 64
        AND namespace NOT GLOB '*[^A-Za-z0-9_-]*'),
    last_version INTEGER NOT NULL CHECK (last_version >= 0),
    PRIMARY KEY (account_id, namespace)
) STRICT;
CREATE TRIGGER account_data_namespaces_step BEFORE UPDATE ON account_data_namespaces
WHEN NEW.last_version IS NOT OLD.last_version + 1
    OR NEW.account_id IS NOT OLD.account_id OR NEW.namespace IS NOT OLD.namespace
BEGIN SELECT RAISE(ABORT, 'a namespace version advances by one'); END;
CREATE TRIGGER account_data_namespaces_kept BEFORE DELETE ON account_data_namespaces
BEGIN SELECT RAISE(ABORT, 'namespace versions are kept'); END;

CREATE TABLE account_data (
    account_id TEXT NOT NULL,
    namespace TEXT NOT NULL,
    key TEXT NOT NULL CHECK (length(key) BETWEEN 1 AND 64 AND key NOT GLOB '*[^a-z0-9._-]*'),
    value TEXT NOT NULL CHECK (length(CAST(value AS BLOB)) <= 8192
        AND json_valid(value) AND json_type(value) IN ('object', 'array')),
    version INTEGER NOT NULL CHECK (version > 0),
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, namespace, key),
    FOREIGN KEY (account_id, namespace)
        REFERENCES account_data_namespaces (account_id, namespace) ON DELETE RESTRICT
) STRICT;
CREATE TRIGGER account_data_limit BEFORE INSERT ON account_data
WHEN (SELECT count(*) FROM account_data
    WHERE account_id = NEW.account_id AND namespace = NEW.namespace) >= 64
BEGIN SELECT RAISE(ABORT, 'a namespace holds at most 64 keys'); END;
CREATE TRIGGER account_data_issued_insert BEFORE INSERT ON account_data
WHEN NEW.version IS NOT (SELECT last_version FROM account_data_namespaces
    WHERE account_id = NEW.account_id AND namespace = NEW.namespace)
BEGIN SELECT RAISE(ABORT, 'a key takes the version its namespace issued'); END;
CREATE TRIGGER account_data_issued_update BEFORE UPDATE ON account_data
WHEN NEW.account_id IS NOT OLD.account_id OR NEW.namespace IS NOT OLD.namespace
    OR NEW.key IS NOT OLD.key OR NEW.version <= OLD.version
    OR NEW.version IS NOT (SELECT last_version FROM account_data_namespaces
        WHERE account_id = NEW.account_id AND namespace = NEW.namespace)
BEGIN SELECT RAISE(ABORT, 'a key takes the version its namespace issued'); END;

CREATE TABLE account_data_changes (
    change_id INTEGER PRIMARY KEY,
    key_id INTEGER NOT NULL UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    account_id TEXT NOT NULL REFERENCES accounts (account_id) ON DELETE RESTRICT,
    namespace TEXT NOT NULL,
    key TEXT NOT NULL,
    version INTEGER NOT NULL CHECK (version >= 0),
    at_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX account_data_changes_by_key ON account_data_changes (account_id, namespace, key);
CREATE TRIGGER account_data_changes_append_only BEFORE UPDATE ON account_data_changes
BEGIN SELECT RAISE(ABORT, 'account data changes are append-only'); END;
CREATE TRIGGER account_data_changes_kept BEFORE DELETE ON account_data_changes
BEGIN SELECT RAISE(ABORT, 'account data changes are kept'); END;

-- The offline admin commands name their operator, as the grants of
-- migration 8 and the identity commands of migration 11 do.
CREATE TRIGGER audit_events_admin_operator_named BEFORE INSERT ON audit_events
WHEN NEW.operator IS NULL AND NEW.action IN
    ('character.renamed.offline', 'character.hidden.offline', 'account.slots.offline')
BEGIN SELECT RAISE(ABORT, 'an offline admin command names its operator'); END;
