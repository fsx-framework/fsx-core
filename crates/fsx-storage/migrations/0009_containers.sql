-- SPDX-License-Identifier: GPL-3.0-only
-- 0009 containers: stashes and ground drops next to bags and merchant
-- stock, and the CONTAINER_CLOSED refusal. Applied migrations are immutable:
-- change the schema with a new file.
--
-- A container has exactly one kind, named in `kind` and matched by exactly
-- one owner shape:
--
--   bag    character_id                    one per character
--   stock  merchant_id                     one per merchant
--   stash  stash_id                        one shared container per stash
--          stash_id and character_id       one per stash and character
--   drop   drop_id, position and bucket    one per opaque drop ID
--
-- Every container keeps fixed limits and an independent version, and is
-- never deleted. A stash's limits follow its configuration only while its
-- contents still fit them. A drop also records its last change and its
-- expiry; it closes once, empty, and a closed container refuses every
-- write: its stacks, its version, its state.
--
-- Versions. A container created at startup or with its character opens at
-- version 1 with no movement. A container created inside a business
-- transaction (a per-character stash on its first item, a drop) opens at
-- version 0 and that transaction advances it to 1, so for every container
-- the version is its opening version plus the operations that moved stock
-- through it (the reconcile check of migration 5 holds unchanged).
--
-- SQLite cannot change a table's columns or CHECKs in place, so
-- `containers` and `operation_receipts` are rebuilt by its documented
-- procedure: the runner applies this step with foreign key enforcement off
-- and requires an empty `foreign_key_check` before commit. Every row, ID
-- and link is copied unchanged; `item_stacks` and `stock_movements` refer
-- to containers by ID and `audit_events` to receipts by sequence, so their
-- references hold. The two `item_stacks` triggers that read `containers`
-- are dropped first and recreated after, with the closed-container rule.

DROP TRIGGER item_stacks_fit_insert;
DROP TRIGGER item_stacks_fit_update;

-- Stash definitions mirrored from `[stashes.<id>]` at startup. Labels,
-- limits and policy follow the configuration; the ID is fixed and a stash
-- is never deleted. A stash removed from the configuration (only possible
-- while it is empty) keeps its row with `removed_at` set.
CREATE TABLE stashes (
    stash_id TEXT PRIMARY KEY CHECK (length(stash_id) BETWEEN 1 AND 48
        AND stash_id GLOB '[a-z]*' AND stash_id NOT GLOB '*[^a-z0-9._-]*'),
    label TEXT NOT NULL CHECK (length(label) BETWEEN 1 AND 48 AND length(CAST(label AS BLOB)) <= 192),
    owner TEXT NOT NULL CHECK (owner IN ('shared', 'character')),
    slot_limit INTEGER NOT NULL CHECK (slot_limit BETWEEN 1 AND 64),
    mass_limit_g INTEGER NOT NULL CHECK (mass_limit_g BETWEEN 1 AND 1000000),
    group_id TEXT CHECK (group_id IS NULL OR (length(group_id) BETWEEN 1 AND 48
        AND group_id GLOB '[a-z]*' AND group_id NOT GLOB '*[^a-z0-9._-]*')),
    min_grade INTEGER CHECK (min_grade IS NULL OR min_grade BETWEEN 0 AND 255),
    on_duty INTEGER NOT NULL CHECK (on_duty IN (0, 1)),
    defined_at INTEGER NOT NULL,
    removed_at INTEGER,
    CHECK ((group_id IS NULL) = (min_grade IS NULL)),
    CHECK (on_duty = 0 OR group_id IS NOT NULL)
) STRICT;
CREATE TRIGGER stashes_id_fixed BEFORE UPDATE OF stash_id ON stashes
BEGIN SELECT RAISE(ABORT, 'a stash ID is fixed'); END;
CREATE TRIGGER stashes_kept BEFORE DELETE ON stashes
BEGIN SELECT RAISE(ABORT, 'stashes are kept'); END;
CREATE TABLE containers_v9 (
    container_id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('bag', 'stock', 'stash', 'drop')),
    character_id TEXT REFERENCES characters (character_id) ON DELETE RESTRICT,
    merchant_id TEXT CHECK (merchant_id IS NULL OR (length(merchant_id) BETWEEN 1 AND 48
        AND merchant_id GLOB '[a-z]*' AND merchant_id NOT GLOB '*[^a-z0-9._-]*')),
    stash_id TEXT REFERENCES stashes (stash_id) ON DELETE RESTRICT,
    -- `drop_` and 16 lowercase hex digits, random and never reused.
    drop_id TEXT CHECK (drop_id IS NULL OR (length(drop_id) = 21 AND drop_id GLOB 'drop_*'
        AND substr(drop_id, 6) NOT GLOB '*[^0-9a-f]*')),
    -- A drop's position in whole centimetres, each within 20,000 m.
    pos_x INTEGER CHECK (pos_x IS NULL OR pos_x BETWEEN -2000000 AND 2000000),
    pos_y INTEGER CHECK (pos_y IS NULL OR pos_y BETWEEN -2000000 AND 2000000),
    pos_z INTEGER CHECK (pos_z IS NULL OR pos_z BETWEEN -2000000 AND 2000000),
    bucket INTEGER CHECK (bucket IS NULL OR bucket BETWEEN 0 AND 2147483647),
    -- A drop's last change, and its expiry (NULL: never).
    changed_at INTEGER,
    expires_at INTEGER,
    closed_at INTEGER,
    closed_reason TEXT CHECK (closed_reason IS NULL
        OR closed_reason IN ('emptied', 'expired', 'cleared')),
    slot_limit INTEGER NOT NULL CHECK (slot_limit BETWEEN 1 AND 64),
    mass_limit_g INTEGER NOT NULL CHECK (mass_limit_g BETWEEN 1 AND 1000000),
    opening_version INTEGER NOT NULL CHECK (opening_version >= 0),
    version INTEGER NOT NULL CHECK (version >= opening_version AND version >= 1),
    created_at INTEGER NOT NULL,
    CHECK ((kind = 'bag' AND character_id IS NOT NULL AND merchant_id IS NULL
            AND stash_id IS NULL AND drop_id IS NULL)
        OR (kind = 'stock' AND merchant_id IS NOT NULL AND character_id IS NULL
            AND stash_id IS NULL AND drop_id IS NULL)
        OR (kind = 'stash' AND stash_id IS NOT NULL AND merchant_id IS NULL AND drop_id IS NULL)
        OR (kind = 'drop' AND drop_id IS NOT NULL AND character_id IS NULL
            AND merchant_id IS NULL AND stash_id IS NULL)),
    CHECK ((kind = 'drop') = (pos_x IS NOT NULL AND pos_y IS NOT NULL AND pos_z IS NOT NULL
        AND bucket IS NOT NULL AND changed_at IS NOT NULL)),
    CHECK (kind = 'drop' OR (pos_x IS NULL AND pos_y IS NULL AND pos_z IS NULL
        AND bucket IS NULL AND changed_at IS NULL AND expires_at IS NULL AND closed_at IS NULL)),
    CHECK (expires_at IS NULL OR expires_at >= changed_at),
    CHECK ((closed_at IS NULL) = (closed_reason IS NULL)),
    -- Opening at version 0: only containers born inside a business
    -- transaction, which also advances them.
    CHECK (opening_version >= 1 OR kind = 'drop' OR (kind = 'stash' AND character_id IS NOT NULL))
) STRICT;

INSERT INTO containers_v9 (container_id, kind, character_id, merchant_id, slot_limit,
    mass_limit_g, opening_version, version, created_at)
SELECT container_id, CASE WHEN character_id IS NOT NULL THEN 'bag' ELSE 'stock' END,
    character_id, merchant_id, slot_limit, mass_limit_g, opening_version, version, created_at
FROM containers;

DROP TABLE containers;
ALTER TABLE containers_v9 RENAME TO containers;

CREATE UNIQUE INDEX containers_one_bag ON containers (character_id) WHERE kind = 'bag';
CREATE UNIQUE INDEX containers_one_stock ON containers (merchant_id) WHERE kind = 'stock';
CREATE UNIQUE INDEX containers_one_shared_stash ON containers (stash_id)
    WHERE kind = 'stash' AND character_id IS NULL;
CREATE UNIQUE INDEX containers_one_character_stash ON containers (stash_id, character_id)
    WHERE kind = 'stash' AND character_id IS NOT NULL;
CREATE UNIQUE INDEX containers_one_drop ON containers (drop_id) WHERE kind = 'drop';
CREATE INDEX containers_drops_by_expiry ON containers (expires_at)
    WHERE kind = 'drop' AND closed_at IS NULL AND expires_at IS NOT NULL;

-- Identity is fixed: kind, owner, position, bucket, opening version and
-- creation never change.
CREATE TRIGGER containers_owner_fixed
BEFORE UPDATE OF container_id, kind, character_id, merchant_id, stash_id, drop_id,
    pos_x, pos_y, pos_z, bucket, opening_version, created_at
ON containers
BEGIN SELECT RAISE(ABORT, 'container owner and limits are fixed'); END;
-- Limits are fixed, except a stash's, which may follow its configuration
-- while its contents still fit.
CREATE TRIGGER containers_limits_fixed BEFORE UPDATE OF slot_limit, mass_limit_g ON containers
WHEN OLD.kind IS NOT 'stash'
BEGIN SELECT RAISE(ABORT, 'container owner and limits are fixed'); END;
CREATE TRIGGER containers_stash_limits_fit BEFORE UPDATE OF slot_limit, mass_limit_g ON containers
WHEN OLD.kind = 'stash' AND (
    EXISTS (SELECT 1 FROM item_stacks s WHERE s.container_id = OLD.container_id
        AND s.slot > NEW.slot_limit)
    OR (SELECT coalesce(sum(s.quantity * d.mass_g), 0) FROM item_stacks s
        JOIN item_definitions d ON d.item_id = s.item_id
        WHERE s.container_id = OLD.container_id) > NEW.mass_limit_g)
BEGIN SELECT RAISE(ABORT, 'a stash limit change must fit what the stash holds'); END;
CREATE TRIGGER containers_version_steps BEFORE UPDATE OF version ON containers
WHEN NEW.version IS NOT OLD.version + 1
BEGIN SELECT RAISE(ABORT, 'a container version advances by one'); END;
CREATE TRIGGER containers_kept BEFORE DELETE ON containers
BEGIN SELECT RAISE(ABORT, 'containers are kept'); END;
CREATE TRIGGER containers_stock_needs_merchant BEFORE INSERT ON containers
WHEN NEW.merchant_id IS NOT NULL
    AND NOT EXISTS (SELECT 1 FROM merchants WHERE merchant_id = NEW.merchant_id)
BEGIN SELECT RAISE(ABORT, 'a stock container needs its merchant'); END;
-- A new container is open; a new stash container names a defined stash of
-- the matching owner, and a per-character one an active character.
CREATE TRIGGER containers_born_open BEFORE INSERT ON containers
WHEN NEW.closed_at IS NOT NULL
    OR (NEW.kind = 'stash' AND NOT EXISTS (SELECT 1 FROM stashes t
        WHERE t.stash_id = NEW.stash_id AND t.removed_at IS NULL
        AND t.owner = CASE WHEN NEW.character_id IS NULL THEN 'shared' ELSE 'character' END))
BEGIN SELECT RAISE(ABORT, 'a new container is open and matches its stash'); END;
-- Closed for good: no version step, no expiry change, nothing reopens it.
CREATE TRIGGER containers_closed_kept_closed BEFORE UPDATE ON containers
WHEN OLD.closed_at IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'a closed container refuses every write'); END;
-- A drop closes once it is empty: its stacks leave first, as a transfer or
-- as recorded removals.
CREATE TRIGGER containers_close_empty BEFORE UPDATE OF closed_at ON containers
WHEN NEW.closed_at IS NOT NULL
    AND EXISTS (SELECT 1 FROM item_stacks WHERE container_id = OLD.container_id)
BEGIN SELECT RAISE(ABORT, 'a container closes only once it is empty'); END;

-- A stash's owner changes, and a stash leaves the configuration, only
-- while every container of it is empty: anything else would orphan or
-- merge stock.
CREATE TRIGGER stashes_owner_empty BEFORE UPDATE OF owner ON stashes
WHEN NEW.owner IS NOT OLD.owner AND EXISTS (SELECT 1 FROM item_stacks s
    JOIN containers c ON c.container_id = s.container_id WHERE c.stash_id = OLD.stash_id)
BEGIN SELECT RAISE(ABORT, 'a stash that holds items keeps its owner'); END;
CREATE TRIGGER stashes_removed_empty BEFORE UPDATE OF removed_at ON stashes
WHEN NEW.removed_at IS NOT NULL AND EXISTS (SELECT 1 FROM item_stacks s
    JOIN containers c ON c.container_id = s.container_id WHERE c.stash_id = OLD.stash_id)
BEGIN SELECT RAISE(ABORT, 'a stash that holds items stays configured'); END;

-- Stacks stay inside their container's slots and their item's stack
-- limit, and never enter a closed container.
CREATE TRIGGER item_stacks_fit_insert BEFORE INSERT ON item_stacks
WHEN NEW.slot > (SELECT slot_limit FROM containers WHERE container_id = NEW.container_id)
    OR NEW.quantity > (SELECT stack_limit FROM item_definitions WHERE item_id = NEW.item_id)
BEGIN SELECT RAISE(ABORT, 'stack exceeds its slot or stack limit'); END;
CREATE TRIGGER item_stacks_fit_update BEFORE UPDATE ON item_stacks
WHEN NEW.container_id IS NOT OLD.container_id OR NEW.slot IS NOT OLD.slot
    OR NEW.item_id IS NOT OLD.item_id
    OR NEW.quantity > (SELECT stack_limit FROM item_definitions WHERE item_id = NEW.item_id)
BEGIN SELECT RAISE(ABORT, 'a stack changes only its quantity, within its stack limit'); END;
CREATE TRIGGER item_stacks_open_container BEFORE INSERT ON item_stacks
WHEN (SELECT closed_at FROM containers WHERE container_id = NEW.container_id) IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'a closed container refuses every write'); END;

-- Receipts gain the CONTAINER_CLOSED refusal. The table is rebuilt exactly as
-- migration 7 left it, with every row and its pruned state, and its three
-- triggers are recreated unchanged.
CREATE TABLE operation_receipts_v9 (
    key_id INTEGER PRIMARY KEY REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    era_id TEXT NOT NULL REFERENCES operation_eras (era_id) ON DELETE RESTRICT,
    command TEXT NOT NULL,
    command_version TEXT NOT NULL,
    intent TEXT,
    status TEXT NOT NULL CHECK (status IN ('committed', 'declined', 'cancelled')),
    reason TEXT CHECK (reason IN ('SLOT_TAKEN', 'POLICY_DENIED', 'STATE_CHANGED', 'LIMIT_EXCEEDED',
        'RECIPIENT_UNAVAILABLE', 'INSUFFICIENT_FUNDS', 'OFFER_CHANGED', 'OUT_OF_STOCK', 'NO_CAPACITY',
        'CONTAINER_CLOSED', 'CANCELLED')),
    result TEXT,
    sequence INTEGER NOT NULL UNIQUE CHECK (sequence > 0),
    completed_at INTEGER NOT NULL,
    -- Set when the era was pruned: the body is gone, the links remain.
    pruned_at INTEGER,
    CHECK (pruned_at IS NULL OR (intent IS NULL AND result IS NULL)),
    CHECK ((status = 'committed' AND reason IS NULL
            AND ((intent IS NOT NULL AND result IS NOT NULL) OR pruned_at IS NOT NULL))
        OR (status = 'declined' AND result IS NULL AND reason IS NOT NULL
            AND (intent IS NOT NULL OR pruned_at IS NOT NULL))
        OR (status = 'cancelled' AND intent IS NULL AND result IS NULL AND reason = 'CANCELLED'))
) STRICT;

INSERT INTO operation_receipts_v9 (key_id, era_id, command, command_version, intent, status,
    reason, result, sequence, completed_at, pruned_at)
SELECT key_id, era_id, command, command_version, intent, status, reason, result, sequence,
    completed_at, pruned_at
FROM operation_receipts;

DROP TABLE operation_receipts;
ALTER TABLE operation_receipts_v9 RENAME TO operation_receipts;

CREATE TRIGGER operation_receipts_open_era BEFORE INSERT ON operation_receipts
WHEN NEW.pruned_at IS NOT NULL
    OR (SELECT state FROM operation_eras WHERE era_id = NEW.era_id) IS NOT 'open'
BEGIN SELECT RAISE(ABORT, 'a new receipt is whole and in the open era'); END;
CREATE TRIGGER operation_receipts_immutable BEFORE UPDATE ON operation_receipts
WHEN NOT (OLD.pruned_at IS NULL AND NEW.intent IS NULL AND NEW.result IS NULL
    AND NEW.key_id = OLD.key_id AND NEW.era_id = OLD.era_id
    AND NEW.command = OLD.command AND NEW.command_version = OLD.command_version
    AND NEW.status = OLD.status AND NEW.reason IS OLD.reason
    AND NEW.sequence = OLD.sequence AND NEW.completed_at = OLD.completed_at
    AND (SELECT state FROM operation_eras WHERE era_id = OLD.era_id) = 'pruned'
    AND NEW.pruned_at IS (SELECT pruned_at FROM operation_eras WHERE era_id = OLD.era_id))
BEGIN SELECT RAISE(ABORT, 'operation receipts are immutable; only a pruned era compacts them'); END;
CREATE TRIGGER operation_receipts_kept BEFORE DELETE ON operation_receipts
BEGIN SELECT RAISE(ABORT, 'operation receipts are kept'); END;
