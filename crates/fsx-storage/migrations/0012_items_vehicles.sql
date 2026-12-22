-- SPDX-License-Identifier: GPL-3.0-only
-- items and vehicles: unique items with instances and metadata, the
-- vehicles module with its vehicle containers, resource grant budgets and
-- the BUDGET_EXCEEDED refusal. Its number is `ITEMS_VEHICLES_MIGRATION` in
-- migrate.rs, the only place that names it. Applied migrations are immutable:
-- change the schema with a new file.
--
-- Unique items. `item_definitions.unique_instances = 1` (stack limit 1)
-- makes every unit an instance: a row of `item_instances` with an opaque
-- ID and a metadata object of at most 1 KiB, held by exactly one stack
-- while it exists and by none once a removal ended it. A movement of a
-- unique item lists the instances it moved in `instance_movements`, one
-- per unit, so conservation and reconcile count instances as well as
-- units. A metadata change is journaled in `instance_changes` against the
-- container that held the instance, whose version it advanced.
--
-- Vehicles. `vehicles` holds each registered vehicle: model, unique plate
-- and VIN, owner, class, where it is stored, props and a version that
-- `vehicle_changes` journals once per operation. `vehicle_keys` lists key
-- holders. A vehicle's trunk and glovebox are containers of kind
-- `vehicle`, created by their first item at version 0 like a
-- per-character stash.
--
-- Budgets. `grant_spends` records what each `inventory.grant` and
-- `vehicle.register` spent of its resource's hourly budget, so the budget
-- survives a restart and a reconcile ties each spend to its receipt.
--
-- SQLite cannot change a CHECK in place, so `containers` (the new kind)
-- and `operation_receipts` (the new reason) are rebuilt by its documented
-- procedure, as migration 9 did: the runner applies this step with foreign
-- key enforcement off and requires an empty `foreign_key_check` before
-- commit. Every row, ID and link is copied unchanged. The triggers on
-- other tables that read `containers` are dropped first and recreated
-- after, unchanged.

DROP TRIGGER item_stacks_fit_insert;
DROP TRIGGER item_stacks_fit_update;
DROP TRIGGER item_stacks_open_container;
DROP TRIGGER stashes_owner_empty;
DROP TRIGGER stashes_removed_empty;

-- Item definitions: whether each unit is an instance, versioned like the
-- other fields. A definition turns unique or fungible only while no
-- container holds the item.
ALTER TABLE item_definitions ADD COLUMN unique_instances INTEGER NOT NULL DEFAULT 0
    CHECK (unique_instances IN (0, 1) AND (unique_instances = 0 OR stack_limit = 1));
ALTER TABLE item_definition_versions ADD COLUMN unique_instances INTEGER NOT NULL DEFAULT 0;
DROP TRIGGER item_definitions_record_insert;
DROP TRIGGER item_definitions_record_update;
CREATE TRIGGER item_definitions_record_insert AFTER INSERT ON item_definitions
BEGIN
    INSERT INTO item_definition_versions
        (item_id, version, label, mass_g, stack_limit, defined_at, unique_instances)
    VALUES (NEW.item_id, NEW.version, NEW.label, NEW.mass_g, NEW.stack_limit, NEW.defined_at,
        NEW.unique_instances);
END;
CREATE TRIGGER item_definitions_record_update AFTER UPDATE ON item_definitions
BEGIN
    INSERT INTO item_definition_versions
        (item_id, version, label, mass_g, stack_limit, defined_at, unique_instances)
    VALUES (NEW.item_id, NEW.version, NEW.label, NEW.mass_g, NEW.stack_limit, NEW.defined_at,
        NEW.unique_instances);
END;
CREATE TRIGGER item_definitions_unique_unheld BEFORE UPDATE OF unique_instances ON item_definitions
WHEN NEW.unique_instances IS NOT OLD.unique_instances
    AND EXISTS (SELECT 1 FROM item_stacks WHERE item_id = NEW.item_id)
BEGIN SELECT RAISE(ABORT, 'a held item keeps whether it is unique; it needs a migration'); END;

-- Instances: fixed identity and issuing operation, metadata replaced only
-- while the instance exists, ended once by a removal, never deleted.
CREATE TABLE item_instances (
    instance_id TEXT PRIMARY KEY CHECK (length(instance_id) BETWEEN 1 AND 64
        AND instance_id NOT GLOB '*[^A-Za-z0-9_-]*'),
    item_id TEXT NOT NULL REFERENCES item_definitions (item_id) ON DELETE RESTRICT,
    metadata TEXT NOT NULL CHECK (json_valid(metadata) AND json_type(metadata) = 'object'
        AND length(CAST(metadata AS BLOB)) <= 1024),
    issued_key_id INTEGER NOT NULL REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    removed_key_id INTEGER REFERENCES operation_keys (key_id) ON DELETE RESTRICT
) STRICT;
CREATE INDEX item_instances_by_item ON item_instances (item_id);
CREATE TRIGGER item_instances_born_unique BEFORE INSERT ON item_instances
WHEN NEW.removed_key_id IS NOT NULL
    OR (SELECT unique_instances FROM item_definitions WHERE item_id = NEW.item_id) IS NOT 1
BEGIN SELECT RAISE(ABORT, 'an instance is born live, of a unique item'); END;
CREATE TRIGGER item_instances_fixed
BEFORE UPDATE OF instance_id, item_id, issued_key_id ON item_instances
BEGIN SELECT RAISE(ABORT, 'an instance keeps its ID, item and issuing operation'); END;
CREATE TRIGGER item_instances_end_once BEFORE UPDATE OF removed_key_id ON item_instances
WHEN OLD.removed_key_id IS NOT NULL OR NEW.removed_key_id IS NULL
    OR EXISTS (SELECT 1 FROM item_stacks WHERE instance_id = OLD.instance_id)
BEGIN SELECT RAISE(ABORT, 'an instance ends once, after it leaves its stack'); END;
CREATE TRIGGER item_instances_metadata_live BEFORE UPDATE OF metadata ON item_instances
WHEN OLD.removed_key_id IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'an ended instance keeps its metadata'); END;
CREATE TRIGGER item_instances_kept BEFORE DELETE ON item_instances
BEGIN SELECT RAISE(ABORT, 'item instances are kept'); END;

-- A unique stack names its live instance of the same item; a fungible one
-- none. An instance is in one stack at most.
ALTER TABLE item_stacks ADD COLUMN instance_id TEXT
    REFERENCES item_instances (instance_id) ON DELETE RESTRICT;
CREATE UNIQUE INDEX item_stacks_one_place_per_instance ON item_stacks (instance_id)
    WHERE instance_id IS NOT NULL;
CREATE TRIGGER item_stacks_instance_matches BEFORE INSERT ON item_stacks
WHEN (NEW.instance_id IS NULL)
        = ((SELECT unique_instances FROM item_definitions WHERE item_id = NEW.item_id) = 1)
    OR (NEW.instance_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM item_instances i
        WHERE i.instance_id = NEW.instance_id AND i.item_id = NEW.item_id
        AND i.removed_key_id IS NULL))
BEGIN SELECT RAISE(ABORT, 'a unique stack holds its own live instance, a fungible one none'); END;
CREATE TRIGGER item_stacks_instance_fixed BEFORE UPDATE OF instance_id ON item_stacks
WHEN NEW.instance_id IS NOT OLD.instance_id
BEGIN SELECT RAISE(ABORT, 'a stack keeps its instance'); END;

-- The instances one movement moved: one per unit of a unique item.
CREATE TABLE instance_movements (
    movement_id INTEGER NOT NULL REFERENCES stock_movements (movement_id) ON DELETE RESTRICT,
    instance_id TEXT NOT NULL REFERENCES item_instances (instance_id) ON DELETE RESTRICT,
    PRIMARY KEY (movement_id, instance_id)
) STRICT;
CREATE INDEX instance_movements_by_instance ON instance_movements (instance_id);
CREATE TRIGGER instance_movements_match BEFORE INSERT ON instance_movements
WHEN (SELECT item_id FROM item_instances WHERE instance_id = NEW.instance_id)
    IS NOT (SELECT item_id FROM stock_movements WHERE movement_id = NEW.movement_id)
BEGIN SELECT RAISE(ABORT, 'a moved instance is of the moved item'); END;
CREATE TRIGGER instance_movements_append_only BEFORE UPDATE ON instance_movements
BEGIN SELECT RAISE(ABORT, 'instance movements are append-only'); END;
CREATE TRIGGER instance_movements_kept BEFORE DELETE ON instance_movements
BEGIN SELECT RAISE(ABORT, 'instance movements are kept'); END;

-- Vehicles. Identity, plate, VIN, model, class and registration are
-- fixed; the version advances by one per change; never deleted.
CREATE TABLE vehicles (
    vehicle_id TEXT PRIMARY KEY CHECK (length(vehicle_id) BETWEEN 1 AND 64
        AND vehicle_id NOT GLOB '*[^A-Za-z0-9_-]*'),
    model TEXT NOT NULL CHECK (length(model) BETWEEN 1 AND 32 AND model NOT GLOB '*[^a-z0-9_]*'),
    plate TEXT NOT NULL UNIQUE CHECK (length(plate) BETWEEN 1 AND 8
        AND plate NOT GLOB '*[^A-Z0-9 ]*' AND plate NOT GLOB ' *' AND plate NOT GLOB '* '),
    vin TEXT NOT NULL UNIQUE CHECK (length(vin) = 17 AND vin NOT GLOB '*[^0-9A-HJ-NPR-Z]*'),
    owner_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    class TEXT NOT NULL CHECK (length(class) BETWEEN 1 AND 32 AND class NOT GLOB '*[^a-z0-9_]*'),
    stored TEXT NOT NULL CHECK (stored IN ('impound', 'out') OR (stored GLOB 'garage:?*'
        AND length(stored) <= 39 AND substr(stored, 8) NOT GLOB '*[^a-z0-9_]*')),
    props TEXT NOT NULL CHECK (json_valid(props) AND json_type(props) = 'object'
        AND length(CAST(props AS BLOB)) <= 4096),
    version INTEGER NOT NULL CHECK (version >= 1),
    registered_at INTEGER NOT NULL,
    changed_at INTEGER NOT NULL
) STRICT;
CREATE INDEX vehicles_by_owner ON vehicles (owner_id, vehicle_id);
CREATE TRIGGER vehicles_born_first BEFORE INSERT ON vehicles
WHEN NEW.version IS NOT 1
BEGIN SELECT RAISE(ABORT, 'a vehicle is registered at version 1'); END;
CREATE TRIGGER vehicles_fixed
BEFORE UPDATE OF vehicle_id, model, plate, vin, class, registered_at ON vehicles
BEGIN SELECT RAISE(ABORT, 'a vehicle keeps its identity, plate, VIN, model and class'); END;
CREATE TRIGGER vehicles_version_steps BEFORE UPDATE ON vehicles
WHEN NEW.version IS NOT OLD.version + 1
BEGIN SELECT RAISE(ABORT, 'a vehicle change advances its version by one'); END;
CREATE TRIGGER vehicles_kept BEFORE DELETE ON vehicles
BEGIN SELECT RAISE(ABORT, 'vehicles are kept'); END;

CREATE TABLE vehicle_keys (
    vehicle_id TEXT NOT NULL REFERENCES vehicles (vehicle_id) ON DELETE RESTRICT,
    character_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    PRIMARY KEY (vehicle_id, character_id)
) STRICT;
CREATE INDEX vehicle_keys_by_character ON vehicle_keys (character_id, vehicle_id);
CREATE TRIGGER vehicle_keys_at_most_eight BEFORE INSERT ON vehicle_keys
WHEN (SELECT count(*) FROM vehicle_keys WHERE vehicle_id = NEW.vehicle_id) >= 8
BEGIN SELECT RAISE(ABORT, 'a vehicle has at most 8 key holders'); END;
CREATE TRIGGER vehicle_keys_fixed BEFORE UPDATE ON vehicle_keys
BEGIN SELECT RAISE(ABORT, 'a key holder row is replaced, never changed'); END;

-- Append-only. One row per operation that changed a vehicle: what it did
-- and the version, owner and storage afterwards.
CREATE TABLE vehicle_changes (
    change_id INTEGER PRIMARY KEY,
    key_id INTEGER NOT NULL UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    vehicle_id TEXT NOT NULL REFERENCES vehicles (vehicle_id) ON DELETE RESTRICT,
    action TEXT NOT NULL CHECK (action IN ('register', 'stored', 'props', 'transfer', 'keys')),
    version INTEGER NOT NULL CHECK (version >= 1),
    owner_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    stored TEXT NOT NULL,
    at INTEGER NOT NULL,
    UNIQUE (vehicle_id, version),
    CHECK ((action = 'register') = (version = 1))
) STRICT;
CREATE TRIGGER vehicle_changes_append_only BEFORE UPDATE ON vehicle_changes
BEGIN SELECT RAISE(ABORT, 'vehicle changes are append-only'); END;
CREATE TRIGGER vehicle_changes_kept BEFORE DELETE ON vehicle_changes
BEGIN SELECT RAISE(ABORT, 'vehicle changes are kept'); END;

-- Append-only. What a grant or registration spent of its resource's
-- hourly budget, by item or model.
CREATE TABLE grant_spends (
    spend_id INTEGER PRIMARY KEY,
    key_id INTEGER NOT NULL UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    resource TEXT NOT NULL CHECK (length(resource) BETWEEN 1 AND 64),
    budget TEXT NOT NULL CHECK (budget IN ('grant_items', 'register_vehicles')),
    subject TEXT NOT NULL CHECK (length(subject) BETWEEN 1 AND 48),
    quantity INTEGER NOT NULL CHECK (quantity BETWEEN 1 AND 100),
    at INTEGER NOT NULL
) STRICT;
CREATE INDEX grant_spends_window ON grant_spends (resource, budget, subject, at);
CREATE TRIGGER grant_spends_append_only BEFORE UPDATE ON grant_spends
BEGIN SELECT RAISE(ABORT, 'grant spends are append-only'); END;
CREATE TRIGGER grant_spends_kept BEFORE DELETE ON grant_spends
BEGIN SELECT RAISE(ABORT, 'grant spends are kept'); END;

-- Containers gain the kind `vehicle`: a vehicle's `trunk` or `glovebox`,
-- one each, opened by its first item at version 0.
CREATE TABLE containers_v11 (
    container_id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('bag', 'stock', 'stash', 'drop', 'vehicle')),
    character_id TEXT REFERENCES characters (character_id) ON DELETE RESTRICT,
    merchant_id TEXT CHECK (merchant_id IS NULL OR (length(merchant_id) BETWEEN 1 AND 48
        AND merchant_id GLOB '[a-z]*' AND merchant_id NOT GLOB '*[^a-z0-9._-]*')),
    stash_id TEXT REFERENCES stashes (stash_id) ON DELETE RESTRICT,
    drop_id TEXT CHECK (drop_id IS NULL OR (length(drop_id) = 21 AND drop_id GLOB 'drop_*'
        AND substr(drop_id, 6) NOT GLOB '*[^0-9a-f]*')),
    vehicle_id TEXT REFERENCES vehicles (vehicle_id) ON DELETE RESTRICT,
    part TEXT CHECK (part IS NULL OR part IN ('trunk', 'glovebox')),
    pos_x INTEGER CHECK (pos_x IS NULL OR pos_x BETWEEN -2000000 AND 2000000),
    pos_y INTEGER CHECK (pos_y IS NULL OR pos_y BETWEEN -2000000 AND 2000000),
    pos_z INTEGER CHECK (pos_z IS NULL OR pos_z BETWEEN -2000000 AND 2000000),
    bucket INTEGER CHECK (bucket IS NULL OR bucket BETWEEN 0 AND 2147483647),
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
            AND merchant_id IS NULL AND stash_id IS NULL)
        OR (kind = 'vehicle' AND character_id IS NULL AND merchant_id IS NULL
            AND stash_id IS NULL AND drop_id IS NULL)),
    CHECK ((kind = 'vehicle') = (vehicle_id IS NOT NULL AND part IS NOT NULL)),
    CHECK (kind = 'vehicle' OR (vehicle_id IS NULL AND part IS NULL)),
    CHECK ((kind = 'drop') = (pos_x IS NOT NULL AND pos_y IS NOT NULL AND pos_z IS NOT NULL
        AND bucket IS NOT NULL AND changed_at IS NOT NULL)),
    CHECK (kind = 'drop' OR (pos_x IS NULL AND pos_y IS NULL AND pos_z IS NULL
        AND bucket IS NULL AND changed_at IS NULL AND expires_at IS NULL AND closed_at IS NULL)),
    CHECK (expires_at IS NULL OR expires_at >= changed_at),
    CHECK ((closed_at IS NULL) = (closed_reason IS NULL)),
    CHECK (opening_version >= 1 OR kind IN ('drop', 'vehicle')
        OR (kind = 'stash' AND character_id IS NOT NULL))
) STRICT;

INSERT INTO containers_v11 (container_id, kind, character_id, merchant_id, stash_id, drop_id,
    pos_x, pos_y, pos_z, bucket, changed_at, expires_at, closed_at, closed_reason, slot_limit,
    mass_limit_g, opening_version, version, created_at)
SELECT container_id, kind, character_id, merchant_id, stash_id, drop_id, pos_x, pos_y, pos_z,
    bucket, changed_at, expires_at, closed_at, closed_reason, slot_limit, mass_limit_g,
    opening_version, version, created_at
FROM containers;

DROP TABLE containers;
ALTER TABLE containers_v11 RENAME TO containers;

CREATE UNIQUE INDEX containers_one_bag ON containers (character_id) WHERE kind = 'bag';
CREATE UNIQUE INDEX containers_one_stock ON containers (merchant_id) WHERE kind = 'stock';
CREATE UNIQUE INDEX containers_one_shared_stash ON containers (stash_id)
    WHERE kind = 'stash' AND character_id IS NULL;
CREATE UNIQUE INDEX containers_one_character_stash ON containers (stash_id, character_id)
    WHERE kind = 'stash' AND character_id IS NOT NULL;
CREATE UNIQUE INDEX containers_one_drop ON containers (drop_id) WHERE kind = 'drop';
CREATE UNIQUE INDEX containers_one_vehicle_part ON containers (vehicle_id, part)
    WHERE kind = 'vehicle';
CREATE INDEX containers_drops_by_expiry ON containers (expires_at)
    WHERE kind = 'drop' AND closed_at IS NULL AND expires_at IS NOT NULL;

-- Migration 9's container triggers, with vehicles in the fixed identity.
CREATE TRIGGER containers_owner_fixed
BEFORE UPDATE OF container_id, kind, character_id, merchant_id, stash_id, drop_id, vehicle_id,
    part, pos_x, pos_y, pos_z, bucket, opening_version, created_at
ON containers
BEGIN SELECT RAISE(ABORT, 'container owner and limits are fixed'); END;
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
CREATE TRIGGER containers_born_open BEFORE INSERT ON containers
WHEN NEW.closed_at IS NOT NULL
    OR (NEW.kind = 'stash' AND NOT EXISTS (SELECT 1 FROM stashes t
        WHERE t.stash_id = NEW.stash_id AND t.removed_at IS NULL
        AND t.owner = CASE WHEN NEW.character_id IS NULL THEN 'shared' ELSE 'character' END))
    OR (NEW.kind = 'vehicle' AND NOT EXISTS (SELECT 1 FROM vehicles v
        WHERE v.vehicle_id = NEW.vehicle_id))
BEGIN SELECT RAISE(ABORT, 'a new container is open and matches its stash or vehicle'); END;
CREATE TRIGGER containers_closed_kept_closed BEFORE UPDATE ON containers
WHEN OLD.closed_at IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'a closed container refuses every write'); END;
CREATE TRIGGER containers_close_empty BEFORE UPDATE OF closed_at ON containers
WHEN NEW.closed_at IS NOT NULL
    AND EXISTS (SELECT 1 FROM item_stacks WHERE container_id = OLD.container_id)
BEGIN SELECT RAISE(ABORT, 'a container closes only once it is empty'); END;

CREATE TRIGGER stashes_owner_empty BEFORE UPDATE OF owner ON stashes
WHEN NEW.owner IS NOT OLD.owner AND EXISTS (SELECT 1 FROM item_stacks s
    JOIN containers c ON c.container_id = s.container_id WHERE c.stash_id = OLD.stash_id)
BEGIN SELECT RAISE(ABORT, 'a stash that holds items keeps its owner'); END;
CREATE TRIGGER stashes_removed_empty BEFORE UPDATE OF removed_at ON stashes
WHEN NEW.removed_at IS NOT NULL AND EXISTS (SELECT 1 FROM item_stacks s
    JOIN containers c ON c.container_id = s.container_id WHERE c.stash_id = OLD.stash_id)
BEGIN SELECT RAISE(ABORT, 'a stash that holds items stays configured'); END;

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

-- Append-only. One row per instance whose metadata an operation replaced,
-- naming the container whose version that operation advanced.
CREATE TABLE instance_changes (
    change_id INTEGER PRIMARY KEY,
    key_id INTEGER NOT NULL REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    instance_id TEXT NOT NULL REFERENCES item_instances (instance_id) ON DELETE RESTRICT,
    container_id INTEGER NOT NULL REFERENCES containers (container_id) ON DELETE RESTRICT,
    metadata TEXT NOT NULL CHECK (json_valid(metadata)),
    UNIQUE (key_id, instance_id)
) STRICT;
CREATE INDEX instance_changes_by_container ON instance_changes (container_id);
CREATE INDEX instance_changes_by_instance ON instance_changes (instance_id);
CREATE TRIGGER instance_changes_append_only BEFORE UPDATE ON instance_changes
BEGIN SELECT RAISE(ABORT, 'instance changes are append-only'); END;
CREATE TRIGGER instance_changes_kept BEFORE DELETE ON instance_changes
BEGIN SELECT RAISE(ABORT, 'instance changes are kept'); END;

-- Receipts gain the BUDGET_EXCEEDED refusal. The table is rebuilt exactly as
-- migration 9 left it, with every row and its pruned state, and its three
-- triggers are recreated unchanged.
CREATE TABLE operation_receipts_v11 (
    key_id INTEGER PRIMARY KEY REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    era_id TEXT NOT NULL REFERENCES operation_eras (era_id) ON DELETE RESTRICT,
    command TEXT NOT NULL,
    command_version TEXT NOT NULL,
    intent TEXT,
    status TEXT NOT NULL CHECK (status IN ('committed', 'declined', 'cancelled')),
    reason TEXT CHECK (reason IN ('SLOT_TAKEN', 'POLICY_DENIED', 'STATE_CHANGED', 'LIMIT_EXCEEDED',
        'RECIPIENT_UNAVAILABLE', 'INSUFFICIENT_FUNDS', 'OFFER_CHANGED', 'OUT_OF_STOCK', 'NO_CAPACITY',
        'CONTAINER_CLOSED', 'BUDGET_EXCEEDED', 'CANCELLED')),
    result TEXT,
    sequence INTEGER NOT NULL UNIQUE CHECK (sequence > 0),
    completed_at INTEGER NOT NULL,
    pruned_at INTEGER,
    CHECK (pruned_at IS NULL OR (intent IS NULL AND result IS NULL)),
    CHECK ((status = 'committed' AND reason IS NULL
            AND ((intent IS NOT NULL AND result IS NOT NULL) OR pruned_at IS NOT NULL))
        OR (status = 'declined' AND result IS NULL AND reason IS NOT NULL
            AND (intent IS NOT NULL OR pruned_at IS NOT NULL))
        OR (status = 'cancelled' AND intent IS NULL AND result IS NULL AND reason = 'CANCELLED'))
) STRICT;

INSERT INTO operation_receipts_v11 (key_id, era_id, command, command_version, intent, status,
    reason, result, sequence, completed_at, pruned_at)
SELECT key_id, era_id, command, command_version, intent, status, reason, result, sequence,
    completed_at, pruned_at
FROM operation_receipts;

DROP TABLE operation_receipts;
ALTER TABLE operation_receipts_v11 RENAME TO operation_receipts;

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
