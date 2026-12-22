-- SPDX-License-Identifier: GPL-3.0-only
-- 0005 inventory: versioned item definitions, containers with exactly one
-- owner, fungible stacks and the append-only stock movement journal. Applied
-- migrations are immutable: change the schema with a new file.
--
-- Owners. A container has exactly one owner column set: `character_id` (a
-- character's bag) or `merchant_id` (a merchant's finite stock). Each kind
-- has its own unique index, so an owner has at most one container of that
-- kind. Merchants belong to the shop module, so `merchant_id` cannot carry a
-- foreign key yet: until the shop migration drops `containers_stock_needs_shop`
-- and replaces it with a trigger that checks `merchants`, no stock container
-- can be created.

CREATE TABLE item_definitions (
    item_id TEXT PRIMARY KEY CHECK (length(item_id) BETWEEN 1 AND 48
        AND item_id GLOB '[a-z]*' AND item_id NOT GLOB '*[^a-z0-9._-]*'),
    version INTEGER NOT NULL CHECK (version > 0),
    label TEXT NOT NULL CHECK (length(label) BETWEEN 1 AND 48),
    mass_g INTEGER NOT NULL CHECK (mass_g BETWEEN 1 AND 1000000),
    stack_limit INTEGER NOT NULL CHECK (stack_limit BETWEEN 1 AND 100),
    defined_at INTEGER NOT NULL
) STRICT;

-- Every version of every definition, written by the triggers below.
CREATE TABLE item_definition_versions (
    item_id TEXT NOT NULL REFERENCES item_definitions (item_id) ON DELETE RESTRICT,
    version INTEGER NOT NULL CHECK (version > 0),
    label TEXT NOT NULL,
    mass_g INTEGER NOT NULL,
    stack_limit INTEGER NOT NULL,
    defined_at INTEGER NOT NULL,
    PRIMARY KEY (item_id, version)
) STRICT;

-- The limits a new character's bag opens with, mirrored from the config.
CREATE TABLE inventory_settings (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    bag_slot_limit INTEGER NOT NULL CHECK (bag_slot_limit BETWEEN 1 AND 64),
    bag_mass_limit_g INTEGER NOT NULL CHECK (bag_mass_limit_g BETWEEN 1 AND 1000000),
    updated_at INTEGER NOT NULL
) STRICT;

CREATE TABLE containers (
    container_id INTEGER PRIMARY KEY,
    character_id TEXT REFERENCES characters (character_id) ON DELETE RESTRICT,
    merchant_id TEXT CHECK (merchant_id IS NULL OR (length(merchant_id) BETWEEN 1 AND 48
        AND merchant_id GLOB '[a-z]*' AND merchant_id NOT GLOB '*[^a-z0-9._-]*')),
    slot_limit INTEGER NOT NULL CHECK (slot_limit BETWEEN 1 AND 64),
    mass_limit_g INTEGER NOT NULL CHECK (mass_limit_g BETWEEN 1 AND 1000000),
    opening_version INTEGER NOT NULL CHECK (opening_version > 0),
    version INTEGER NOT NULL CHECK (version >= opening_version),
    created_at INTEGER NOT NULL,
    CHECK ((character_id IS NULL) <> (merchant_id IS NULL))
) STRICT;
CREATE UNIQUE INDEX containers_one_bag ON containers (character_id) WHERE character_id IS NOT NULL;
CREATE UNIQUE INDEX containers_one_stock ON containers (merchant_id) WHERE merchant_id IS NOT NULL;

CREATE TABLE item_stacks (
    container_id INTEGER NOT NULL REFERENCES containers (container_id) ON DELETE RESTRICT,
    slot INTEGER NOT NULL CHECK (slot BETWEEN 1 AND 64),
    item_id TEXT NOT NULL REFERENCES item_definitions (item_id) ON DELETE RESTRICT,
    quantity INTEGER NOT NULL CHECK (quantity BETWEEN 1 AND 100),
    PRIMARY KEY (container_id, slot)
) STRICT;
CREATE INDEX item_stacks_by_container_item ON item_stacks (container_id, item_id);
CREATE INDEX item_stacks_by_item ON item_stacks (item_id);

-- Append-only. One row per item moved by one operation: `key_id` links the
-- permanent scoped operation key (receipts may be pruned, keys are kept).
-- A transfer names its source and destination (equal for a move inside one
-- container); issuance has no source and carries the operator's reason and a
-- unique grant key; a future removal has no destination and a reason.
CREATE TABLE stock_movements (
    movement_id INTEGER PRIMARY KEY,
    key_id INTEGER NOT NULL REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    item_id TEXT NOT NULL REFERENCES item_definitions (item_id) ON DELETE RESTRICT,
    quantity INTEGER NOT NULL CHECK (quantity BETWEEN 1 AND 6400),
    source_id INTEGER REFERENCES containers (container_id) ON DELETE RESTRICT,
    destination_id INTEGER REFERENCES containers (container_id) ON DELETE RESTRICT,
    reason TEXT CHECK (reason IS NULL OR length(reason) BETWEEN 1 AND 96),
    grant_key TEXT UNIQUE CHECK (grant_key IS NULL OR
        (length(grant_key) = 64 AND grant_key NOT GLOB '*[^0-9a-f]*')),
    CHECK (source_id IS NOT NULL OR destination_id IS NOT NULL),
    CHECK ((source_id IS NOT NULL AND destination_id IS NOT NULL) = (reason IS NULL)),
    CHECK (grant_key IS NULL OR source_id IS NULL)
) STRICT;
CREATE INDEX stock_movements_by_key ON stock_movements (key_id);
CREATE INDEX stock_movements_by_source ON stock_movements (source_id) WHERE source_id IS NOT NULL;
CREATE INDEX stock_movements_by_destination ON stock_movements (destination_id)
    WHERE destination_id IS NOT NULL;

-- Definitions: a change advances the version by one and is recorded; no
-- deletion. A stack limit below existing stock needs a migration.
CREATE TRIGGER item_definitions_versioned BEFORE UPDATE ON item_definitions
WHEN NEW.item_id IS NOT OLD.item_id OR NEW.version IS NOT OLD.version + 1
BEGIN SELECT RAISE(ABORT, 'an item definition change advances its version by one'); END;
CREATE TRIGGER item_definitions_stock_fits BEFORE UPDATE OF stack_limit ON item_definitions
WHEN EXISTS (SELECT 1 FROM item_stacks WHERE item_id = NEW.item_id AND quantity > NEW.stack_limit)
BEGIN SELECT RAISE(ABORT, 'existing stock exceeds the new stack limit; it needs a migration'); END;
CREATE TRIGGER item_definitions_kept BEFORE DELETE ON item_definitions
BEGIN SELECT RAISE(ABORT, 'item definitions are kept'); END;
CREATE TRIGGER item_definitions_record_insert AFTER INSERT ON item_definitions
BEGIN
    INSERT INTO item_definition_versions (item_id, version, label, mass_g, stack_limit, defined_at)
    VALUES (NEW.item_id, NEW.version, NEW.label, NEW.mass_g, NEW.stack_limit, NEW.defined_at);
END;
CREATE TRIGGER item_definitions_record_update AFTER UPDATE ON item_definitions
BEGIN
    INSERT INTO item_definition_versions (item_id, version, label, mass_g, stack_limit, defined_at)
    VALUES (NEW.item_id, NEW.version, NEW.label, NEW.mass_g, NEW.stack_limit, NEW.defined_at);
END;
CREATE TRIGGER item_definition_versions_immutable BEFORE UPDATE ON item_definition_versions
BEGIN SELECT RAISE(ABORT, 'item definition versions are immutable'); END;
CREATE TRIGGER item_definition_versions_kept BEFORE DELETE ON item_definition_versions
BEGIN SELECT RAISE(ABORT, 'item definition versions are kept'); END;

-- Containers: fixed owner and limits, versions advance one step at a time,
-- never deleted. Stock containers wait for the shop module.
CREATE TRIGGER containers_owner_fixed
BEFORE UPDATE OF container_id, character_id, merchant_id, slot_limit, mass_limit_g, opening_version
ON containers
BEGIN SELECT RAISE(ABORT, 'container owner and limits are fixed'); END;
CREATE TRIGGER containers_version_steps BEFORE UPDATE OF version ON containers
WHEN NEW.version IS NOT OLD.version + 1
BEGIN SELECT RAISE(ABORT, 'a container version advances by one'); END;
CREATE TRIGGER containers_kept BEFORE DELETE ON containers
BEGIN SELECT RAISE(ABORT, 'containers are kept'); END;
CREATE TRIGGER containers_stock_needs_shop BEFORE INSERT ON containers
WHEN NEW.merchant_id IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'merchant stock needs the shop module'); END;

-- Stacks stay inside their container's slots and their item's stack limit.
CREATE TRIGGER item_stacks_fit_insert BEFORE INSERT ON item_stacks
WHEN NEW.slot > (SELECT slot_limit FROM containers WHERE container_id = NEW.container_id)
    OR NEW.quantity > (SELECT stack_limit FROM item_definitions WHERE item_id = NEW.item_id)
BEGIN SELECT RAISE(ABORT, 'stack exceeds its slot or stack limit'); END;
CREATE TRIGGER item_stacks_fit_update BEFORE UPDATE ON item_stacks
WHEN NEW.container_id IS NOT OLD.container_id OR NEW.slot IS NOT OLD.slot
    OR NEW.item_id IS NOT OLD.item_id
    OR NEW.quantity > (SELECT stack_limit FROM item_definitions WHERE item_id = NEW.item_id)
BEGIN SELECT RAISE(ABORT, 'a stack changes only its quantity, within its stack limit'); END;

CREATE TRIGGER stock_movements_append_only BEFORE UPDATE ON stock_movements
BEGIN SELECT RAISE(ABORT, 'stock movements are append-only'); END;
CREATE TRIGGER stock_movements_kept BEFORE DELETE ON stock_movements
BEGIN SELECT RAISE(ABORT, 'stock movements are kept'); END;
