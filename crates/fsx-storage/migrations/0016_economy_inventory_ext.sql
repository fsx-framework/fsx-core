-- SPDX-License-Identifier: GPL-3.0-only
-- economy, inventory and vehicle extensions: joint accounts, the
-- per-character payroll pause, runtime stashes, bag limits, plate changes,
-- deregistration, group-owned vehicles and the restart policy for vehicles
-- left out. Its number is `ECONOMY_INVENTORY_EXT_MIGRATION` in migrate.rs,
-- the only place that names it. It touches no table of migration 15, so it
-- applies the same after 14 or after 15. Applied migrations are immutable:
-- change the schema with a new file.
--
-- Joint accounts. A character creates a shared bank account with a public
-- number; members hold one role each (owner, manage, withdraw, deposit,
-- view) and exactly one is the owner, who never leaves. Every membership
-- change is journalled once per operation. The account's money is a wallet
-- of the new owner kind `account`, in the world's default kind and never
-- negative, posted like every other wallet, so conservation holds as
-- before.
--
-- Payroll pause. Each `money.setPayroll` journals the character's paused
-- flag; the latest entry is the current state, and payroll skips a paused
-- character.
--
-- Runtime stashes. A resource defines and removes stashes at runtime: rows
-- of `stashes` with the defining resource, optionally owned by one
-- character. A runtime stash is shared, keeps its ID and resource, and is
-- removed only when empty, like a configured one; `stash_changes` journals
-- each definition and removal.
--
-- Bag limits. A bag's limits may change while its contents still fit, as
-- a stash's may; each change is journalled.
--
-- Vehicles. A vehicle is owned by a character or by a group with a minimum
-- grade, may change its plate, and may be deregistered: kept with its
-- journal, its plate freed for another vehicle. The restart policy moves
-- vehicles left `out` to a garage or the impound at startup, journalled
-- under one receipt per run, so a journal row's key is no longer unique.
--
-- SQLite cannot change columns, CHECKs or inline constraints in place, so
-- `wallets`, `vehicles` and `vehicle_changes` are rebuilt by its documented
-- procedure: the runner applies this step with foreign key enforcement off
-- and requires an empty `foreign_key_check` before commit. Every row, ID
-- and link is copied unchanged. The triggers of other tables that read
-- them, `ledger_entries_same_currency` and `containers_born_open`, are
-- dropped first and recreated after: the first unchanged, the second also
-- refusing a new part of a deregistered vehicle.

DROP TRIGGER ledger_entries_same_currency;
DROP TRIGGER containers_born_open;

CREATE TABLE joint_accounts (
    account_id TEXT PRIMARY KEY CHECK (length(account_id) BETWEEN 4 AND 22
        AND account_id GLOB 'acc[1-9]*' AND substr(account_id, 4) NOT GLOB '*[^0-9]*'),
    number TEXT UNIQUE CHECK (number IS NULL OR (length(number) BETWEEN 8 AND 16
        AND number NOT GLOB '*[^!-~]*')),
    label TEXT NOT NULL CHECK (length(label) BETWEEN 1 AND 48
        AND length(CAST(label AS BLOB)) <= 192),
    owner_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    key_id INTEGER NOT NULL UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    created_at INTEGER NOT NULL
) STRICT;
CREATE TRIGGER joint_accounts_fixed BEFORE UPDATE ON joint_accounts
BEGIN SELECT RAISE(ABORT, 'a joint account is fixed'); END;
CREATE TRIGGER joint_accounts_kept BEFORE DELETE ON joint_accounts
BEGIN SELECT RAISE(ABORT, 'joint accounts are kept'); END;

CREATE TABLE joint_members (
    account_id TEXT NOT NULL REFERENCES joint_accounts (account_id) ON DELETE RESTRICT,
    character_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    role TEXT NOT NULL CHECK (role IN ('owner', 'manage', 'withdraw', 'deposit', 'view')),
    PRIMARY KEY (account_id, character_id)
) STRICT;
CREATE INDEX joint_members_by_character ON joint_members (character_id, account_id);
CREATE UNIQUE INDEX joint_members_one_owner ON joint_members (account_id) WHERE role = 'owner';
CREATE TRIGGER joint_members_fixed BEFORE UPDATE ON joint_members
WHEN NEW.account_id IS NOT OLD.account_id OR NEW.character_id IS NOT OLD.character_id
    OR OLD.role = 'owner' OR NEW.role = 'owner'
BEGIN SELECT RAISE(ABORT, 'a member keeps its account, and the owner keeps its role'); END;
CREATE TRIGGER joint_members_owner_stays BEFORE DELETE ON joint_members
WHEN OLD.role = 'owner'
BEGIN SELECT RAISE(ABORT, 'the owner of a joint account stays a member'); END;
CREATE TRIGGER joint_members_owner_first BEFORE INSERT ON joint_members
WHEN (NEW.role = 'owner') = EXISTS (SELECT 1 FROM joint_members m
    WHERE m.account_id = NEW.account_id)
    OR (NEW.role = 'owner' AND NEW.character_id IS NOT
        (SELECT owner_id FROM joint_accounts a WHERE a.account_id = NEW.account_id))
BEGIN SELECT RAISE(ABORT, 'the creator joins first, as the one owner'); END;

-- Append-only: one row per operation that changed a membership, with the
-- role afterwards (NULL: removed).
CREATE TABLE joint_member_changes (
    change_id INTEGER PRIMARY KEY,
    key_id INTEGER NOT NULL UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    account_id TEXT NOT NULL REFERENCES joint_accounts (account_id) ON DELETE RESTRICT,
    character_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    role TEXT CHECK (role IS NULL OR role IN ('owner', 'manage', 'withdraw', 'deposit', 'view')),
    at INTEGER NOT NULL
) STRICT;
CREATE INDEX joint_member_changes_by_member ON joint_member_changes
    (account_id, character_id, change_id);
CREATE TRIGGER joint_member_changes_append_only BEFORE UPDATE ON joint_member_changes
BEGIN SELECT RAISE(ABORT, 'joint membership changes are append-only'); END;
CREATE TRIGGER joint_member_changes_kept BEFORE DELETE ON joint_member_changes
BEGIN SELECT RAISE(ABORT, 'joint membership changes are kept'); END;

CREATE TABLE wallets_v16 (
    wallet_id INTEGER PRIMARY KEY,
    owner_kind TEXT NOT NULL CHECK (owner_kind IN ('character', 'clearing', 'merchant', 'group',
        'sink', 'account')),
    character_id TEXT REFERENCES characters (character_id) ON DELETE RESTRICT,
    merchant_id TEXT REFERENCES merchants (merchant_id) ON DELETE RESTRICT,
    group_id TEXT CHECK (group_id IS NULL OR (length(group_id) BETWEEN 1 AND 48
        AND group_id GLOB '[a-z]*' AND group_id NOT GLOB '*[^a-z0-9._-]*')),
    account_id TEXT REFERENCES joint_accounts (account_id) ON DELETE RESTRICT,
    kind TEXT CHECK (kind IS NULL OR (length(kind) BETWEEN 1 AND 32
        AND kind GLOB '[a-z]*' AND kind NOT GLOB '*[^a-z0-9_]*')),
    currency TEXT NOT NULL CHECK (length(currency) = 3 AND currency NOT GLOB '*[^A-Z]*'),
    balance INTEGER NOT NULL,
    opened_at INTEGER NOT NULL,
    CHECK ((owner_kind = 'character') = (character_id IS NOT NULL)),
    CHECK ((owner_kind = 'merchant') = (merchant_id IS NOT NULL)),
    CHECK ((owner_kind = 'group') = (group_id IS NOT NULL)),
    CHECK ((owner_kind = 'account') = (account_id IS NOT NULL)),
    CHECK (owner_kind IN ('character', 'group', 'account') OR kind IS NULL),
    CHECK (owner_kind NOT IN ('character', 'group')
        OR balance BETWEEN -9000000000000 AND 9000000000000),
    CHECK (owner_kind NOT IN ('merchant', 'account') OR balance BETWEEN 0 AND 9000000000000),
    CHECK (owner_kind <> 'clearing' OR balance <= 0),
    CHECK (owner_kind <> 'sink' OR balance >= 0)
) STRICT;

INSERT INTO wallets_v16 (wallet_id, owner_kind, character_id, merchant_id, group_id, account_id,
    kind, currency, balance, opened_at)
SELECT wallet_id, owner_kind, character_id, merchant_id, group_id, NULL, kind, currency,
    balance, opened_at
FROM wallets;

DROP TABLE wallets;
ALTER TABLE wallets_v16 RENAME TO wallets;

CREATE UNIQUE INDEX wallets_one_per_character_kind ON wallets (character_id, currency, kind)
    WHERE owner_kind = 'character' AND kind IS NOT NULL;
CREATE UNIQUE INDEX wallets_one_unassigned_per_character ON wallets (character_id, currency)
    WHERE owner_kind = 'character' AND kind IS NULL;
CREATE UNIQUE INDEX wallets_one_per_group_kind ON wallets (group_id, currency, kind)
    WHERE owner_kind = 'group';
CREATE UNIQUE INDEX wallets_one_per_merchant ON wallets (merchant_id, currency)
    WHERE owner_kind = 'merchant';
CREATE UNIQUE INDEX wallets_one_clearing ON wallets (currency) WHERE owner_kind = 'clearing';
CREATE UNIQUE INDEX wallets_one_sink ON wallets (currency) WHERE owner_kind = 'sink';
CREATE UNIQUE INDEX wallets_one_per_account ON wallets (account_id, currency)
    WHERE owner_kind = 'account';

CREATE TRIGGER wallets_owner_fixed
BEFORE UPDATE OF wallet_id, owner_kind, character_id, merchant_id, group_id, account_id, currency,
    opened_at
ON wallets
BEGIN SELECT RAISE(ABORT, 'wallet ownership and currency are fixed'); END;
CREATE TRIGGER wallets_kind_assigned_once BEFORE UPDATE OF kind ON wallets
WHEN OLD.kind IS NOT NULL OR NEW.kind IS NULL
BEGIN SELECT RAISE(ABORT, 'a wallet keeps its account kind'); END;
CREATE TRIGGER wallets_born_with_kind BEFORE INSERT ON wallets
WHEN NEW.owner_kind IN ('character', 'group', 'account') AND NEW.kind IS NULL
BEGIN SELECT RAISE(ABORT, 'a new character, group or account wallet names its account kind'); END;
CREATE TRIGGER wallets_kept BEFORE DELETE ON wallets
BEGIN SELECT RAISE(ABORT, 'wallets are kept'); END;
CREATE TRIGGER wallets_open_at_zero BEFORE INSERT ON wallets
WHEN NEW.balance <> 0
BEGIN SELECT RAISE(ABORT, 'a wallet opens at zero'); END;
CREATE TRIGGER wallets_default_kind_not_negative BEFORE UPDATE OF balance ON wallets
WHEN NEW.balance < 0 AND (NEW.owner_kind = 'group' OR (NEW.owner_kind = 'character'
    AND (NEW.kind IS NULL OR NEW.kind IS (SELECT default_kind FROM economy_world))))
BEGIN SELECT RAISE(ABORT, 'the default account kind never goes negative'); END;
CREATE TRIGGER wallets_account_in_default_kind BEFORE INSERT ON wallets
WHEN NEW.owner_kind = 'account' AND NEW.kind IS NOT (SELECT default_kind FROM economy_world)
BEGIN SELECT RAISE(ABORT, 'a joint account holds the default account kind'); END;

CREATE TRIGGER ledger_entries_same_currency BEFORE INSERT ON ledger_entries
WHEN (SELECT currency FROM wallets WHERE wallet_id = NEW.wallet_id)
    IS NOT (SELECT currency FROM ledger_transactions WHERE ledger_id = NEW.ledger_id)
BEGIN SELECT RAISE(ABORT, 'a posting must be in its transaction currency'); END;

CREATE TABLE payroll_pause_changes (
    change_id INTEGER PRIMARY KEY,
    key_id INTEGER NOT NULL UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    character_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    paused INTEGER NOT NULL CHECK (paused IN (0, 1)),
    reason TEXT NOT NULL CHECK (length(reason) BETWEEN 1 AND 48
        AND reason NOT GLOB '*[^a-z0-9._-]*'),
    at INTEGER NOT NULL
) STRICT;
CREATE INDEX payroll_pause_changes_latest ON payroll_pause_changes (character_id, change_id);
CREATE TRIGGER payroll_pause_changes_append_only BEFORE UPDATE ON payroll_pause_changes
BEGIN SELECT RAISE(ABORT, 'payroll pauses are append-only'); END;
CREATE TRIGGER payroll_pause_changes_kept BEFORE DELETE ON payroll_pause_changes
BEGIN SELECT RAISE(ABORT, 'payroll pauses are kept'); END;

-- Runtime stashes: the defining resource, and the one character who may
-- open it, if any. A configured stash has neither.
ALTER TABLE stashes ADD COLUMN resource TEXT
    CHECK (resource IS NULL OR (length(resource) BETWEEN 1 AND 64
        AND resource NOT GLOB '*[^A-Za-z0-9_-]*' AND owner = 'shared'));
ALTER TABLE stashes ADD COLUMN owner_character TEXT
    REFERENCES characters (character_id) ON DELETE RESTRICT
    CHECK (owner_character IS NULL OR (resource IS NOT NULL AND group_id IS NULL));
CREATE INDEX stashes_by_resource ON stashes (resource, stash_id) WHERE resource IS NOT NULL;
CREATE TRIGGER stashes_resource_fixed BEFORE UPDATE OF resource ON stashes
WHEN NEW.resource IS NOT OLD.resource
BEGIN SELECT RAISE(ABORT, 'a stash keeps its defining resource'); END;
CREATE TRIGGER stashes_owner_character_empty BEFORE UPDATE OF owner_character ON stashes
WHEN NEW.owner_character IS NOT OLD.owner_character AND EXISTS (SELECT 1 FROM item_stacks s
    JOIN containers c ON c.container_id = s.container_id WHERE c.stash_id = OLD.stash_id)
BEGIN SELECT RAISE(ABORT, 'a stash that holds items keeps its owner'); END;

CREATE TABLE stash_changes (
    change_id INTEGER PRIMARY KEY,
    key_id INTEGER NOT NULL UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    stash_id TEXT NOT NULL REFERENCES stashes (stash_id) ON DELETE RESTRICT,
    action TEXT NOT NULL CHECK (action IN ('define', 'remove')),
    at INTEGER NOT NULL
) STRICT;
CREATE INDEX stash_changes_by_stash ON stash_changes (stash_id, change_id);
CREATE TRIGGER stash_changes_append_only BEFORE UPDATE ON stash_changes
BEGIN SELECT RAISE(ABORT, 'stash changes are append-only'); END;
CREATE TRIGGER stash_changes_kept BEFORE DELETE ON stash_changes
BEGIN SELECT RAISE(ABORT, 'stash changes are kept'); END;

-- A bag's limits may change like a stash's: only while what it holds fits.
DROP TRIGGER containers_limits_fixed;
DROP TRIGGER containers_stash_limits_fit;
CREATE TRIGGER containers_limits_fixed BEFORE UPDATE OF slot_limit, mass_limit_g ON containers
WHEN OLD.kind NOT IN ('stash', 'bag')
BEGIN SELECT RAISE(ABORT, 'container owner and limits are fixed'); END;
CREATE TRIGGER containers_limits_fit BEFORE UPDATE OF slot_limit, mass_limit_g ON containers
WHEN OLD.kind IN ('stash', 'bag') AND (
    EXISTS (SELECT 1 FROM item_stacks s WHERE s.container_id = OLD.container_id
        AND s.slot > NEW.slot_limit)
    OR (SELECT coalesce(sum(s.quantity * d.mass_g), 0) FROM item_stacks s
        JOIN item_definitions d ON d.item_id = s.item_id
        WHERE s.container_id = OLD.container_id) > NEW.mass_limit_g)
BEGIN SELECT RAISE(ABORT, 'a limit change must fit what the container holds'); END;

CREATE TABLE bag_limit_changes (
    change_id INTEGER PRIMARY KEY,
    key_id INTEGER NOT NULL UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    character_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    slot_limit INTEGER NOT NULL CHECK (slot_limit BETWEEN 1 AND 64),
    mass_limit_g INTEGER NOT NULL CHECK (mass_limit_g BETWEEN 1 AND 1000000),
    at INTEGER NOT NULL
) STRICT;
CREATE INDEX bag_limit_changes_latest ON bag_limit_changes (character_id, change_id);
CREATE TRIGGER bag_limit_changes_append_only BEFORE UPDATE ON bag_limit_changes
BEGIN SELECT RAISE(ABORT, 'bag limit changes are append-only'); END;
CREATE TRIGGER bag_limit_changes_kept BEFORE DELETE ON bag_limit_changes
BEGIN SELECT RAISE(ABORT, 'bag limit changes are kept'); END;

CREATE TABLE vehicles_v16 (
    vehicle_id TEXT PRIMARY KEY CHECK (length(vehicle_id) BETWEEN 1 AND 64
        AND vehicle_id NOT GLOB '*[^A-Za-z0-9_-]*'),
    model TEXT NOT NULL CHECK (length(model) BETWEEN 1 AND 32 AND model NOT GLOB '*[^a-z0-9_]*'),
    plate TEXT NOT NULL CHECK (length(plate) BETWEEN 1 AND 8
        AND plate NOT GLOB '*[^A-Z0-9 ]*' AND plate NOT GLOB ' *' AND plate NOT GLOB '* '),
    vin TEXT NOT NULL UNIQUE CHECK (length(vin) = 17 AND vin NOT GLOB '*[^0-9A-HJ-NPR-Z]*'),
    owner_kind TEXT NOT NULL CHECK (owner_kind IN ('character', 'group')),
    -- A character ID, or a group ID; no foreign key: a character owner is
    -- checked by trigger, a group may leave the configuration.
    owner_id TEXT NOT NULL CHECK (length(owner_id) BETWEEN 1 AND 64),
    min_grade INTEGER CHECK (min_grade IS NULL OR min_grade BETWEEN 0 AND 255),
    class TEXT NOT NULL CHECK (length(class) BETWEEN 1 AND 32 AND class NOT GLOB '*[^a-z0-9_]*'),
    stored TEXT NOT NULL CHECK (stored IN ('impound', 'out') OR (stored GLOB 'garage:?*'
        AND length(stored) <= 39 AND substr(stored, 8) NOT GLOB '*[^a-z0-9_]*')),
    props TEXT NOT NULL CHECK (json_valid(props) AND json_type(props) = 'object'
        AND length(CAST(props AS BLOB)) <= 4096),
    version INTEGER NOT NULL CHECK (version >= 1),
    registered_at INTEGER NOT NULL,
    changed_at INTEGER NOT NULL,
    deregistered_at INTEGER,
    CHECK ((owner_kind = 'group') = (min_grade IS NOT NULL))
) STRICT;

INSERT INTO vehicles_v16 (vehicle_id, model, plate, vin, owner_kind, owner_id, min_grade, class,
    stored, props, version, registered_at, changed_at, deregistered_at)
SELECT vehicle_id, model, plate, vin, 'character', owner_id, NULL, class, stored, props, version,
    registered_at, changed_at, NULL
FROM vehicles;

DROP TABLE vehicles;
ALTER TABLE vehicles_v16 RENAME TO vehicles;

CREATE TRIGGER containers_born_open BEFORE INSERT ON containers
WHEN NEW.closed_at IS NOT NULL
    OR (NEW.kind = 'stash' AND NOT EXISTS (SELECT 1 FROM stashes t
        WHERE t.stash_id = NEW.stash_id AND t.removed_at IS NULL
        AND t.owner = CASE WHEN NEW.character_id IS NULL THEN 'shared' ELSE 'character' END))
    OR (NEW.kind = 'vehicle' AND NOT EXISTS (SELECT 1 FROM vehicles v
        WHERE v.vehicle_id = NEW.vehicle_id AND v.deregistered_at IS NULL))
BEGIN SELECT RAISE(ABORT, 'a new container is open and matches its stash or vehicle'); END;

-- A plate is unique among registered vehicles; a deregistered one frees it.
CREATE UNIQUE INDEX vehicles_one_plate ON vehicles (plate) WHERE deregistered_at IS NULL;
CREATE INDEX vehicles_by_owner ON vehicles (owner_kind, owner_id, vehicle_id)
    WHERE deregistered_at IS NULL;
CREATE INDEX vehicles_out ON vehicles (vehicle_id)
    WHERE stored = 'out' AND deregistered_at IS NULL;
CREATE TRIGGER vehicles_born_first BEFORE INSERT ON vehicles
WHEN NEW.version IS NOT 1 OR NEW.deregistered_at IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'a vehicle is registered at version 1'); END;
CREATE TRIGGER vehicles_fixed
BEFORE UPDATE OF vehicle_id, model, vin, class, registered_at ON vehicles
BEGIN SELECT RAISE(ABORT, 'a vehicle keeps its identity, VIN, model and class'); END;
CREATE TRIGGER vehicles_version_steps BEFORE UPDATE ON vehicles
WHEN NEW.version IS NOT OLD.version + 1
BEGIN SELECT RAISE(ABORT, 'a vehicle change advances its version by one'); END;
CREATE TRIGGER vehicles_deregistered_kept BEFORE UPDATE ON vehicles
WHEN OLD.deregistered_at IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'a deregistered vehicle is kept as it was'); END;
CREATE TRIGGER vehicles_kept BEFORE DELETE ON vehicles
BEGIN SELECT RAISE(ABORT, 'vehicles are kept'); END;
CREATE TRIGGER vehicles_character_owner_insert BEFORE INSERT ON vehicles
WHEN NEW.owner_kind = 'character'
    AND NOT EXISTS (SELECT 1 FROM characters c WHERE c.character_id = NEW.owner_id)
BEGIN SELECT RAISE(ABORT, 'a vehicle owner is a character or a group'); END;
CREATE TRIGGER vehicles_character_owner_update BEFORE UPDATE OF owner_kind, owner_id ON vehicles
WHEN NEW.owner_kind = 'character'
    AND NOT EXISTS (SELECT 1 FROM characters c WHERE c.character_id = NEW.owner_id)
BEGIN SELECT RAISE(ABORT, 'a vehicle owner is a character or a group'); END;

CREATE TABLE vehicle_changes_v16 (
    change_id INTEGER PRIMARY KEY,
    key_id INTEGER NOT NULL REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    vehicle_id TEXT NOT NULL REFERENCES vehicles (vehicle_id) ON DELETE RESTRICT,
    action TEXT NOT NULL CHECK (action IN ('register', 'stored', 'props', 'transfer', 'keys',
        'plate', 'deregister', 'restart')),
    version INTEGER NOT NULL CHECK (version >= 1),
    owner_kind TEXT NOT NULL CHECK (owner_kind IN ('character', 'group')),
    owner_id TEXT NOT NULL CHECK (length(owner_id) BETWEEN 1 AND 64),
    plate TEXT NOT NULL,
    stored TEXT NOT NULL,
    at INTEGER NOT NULL,
    UNIQUE (vehicle_id, version),
    CHECK ((action = 'register') = (version = 1))
) STRICT;

INSERT INTO vehicle_changes_v16 (change_id, key_id, vehicle_id, action, version, owner_kind,
    owner_id, plate, stored, at)
SELECT c.change_id, c.key_id, c.vehicle_id, c.action, c.version, 'character', c.owner_id,
    v.plate, c.stored, c.at
FROM vehicle_changes c JOIN vehicles v ON v.vehicle_id = c.vehicle_id;

DROP TABLE vehicle_changes;
ALTER TABLE vehicle_changes_v16 RENAME TO vehicle_changes;

-- Every committed command but the restart policy changes one vehicle, so
-- its key journals once; a restart run's key journals each vehicle it
-- moved.
CREATE INDEX vehicle_changes_by_key ON vehicle_changes (key_id);
CREATE TRIGGER vehicle_changes_one_per_key BEFORE INSERT ON vehicle_changes
WHEN NEW.action <> 'restart'
    AND EXISTS (SELECT 1 FROM vehicle_changes c WHERE c.key_id = NEW.key_id)
BEGIN SELECT RAISE(ABORT, 'an operation changes one vehicle once'); END;
CREATE TRIGGER vehicle_changes_append_only BEFORE UPDATE ON vehicle_changes
BEGIN SELECT RAISE(ABORT, 'vehicle changes are append-only'); END;
CREATE TRIGGER vehicle_changes_kept BEFORE DELETE ON vehicle_changes
BEGIN SELECT RAISE(ABORT, 'vehicle changes are kept'); END;
