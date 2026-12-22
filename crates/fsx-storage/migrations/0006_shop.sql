-- SPDX-License-Identifier: GPL-3.0-only
-- 0006 shop: merchants with their stock containers and settlement wallets,
-- immutable versioned offers with one active version each, and the sale
-- journal linking each purchase's ledger transaction, stock movement, offer
-- and receipt. Applied migrations are immutable: change the schema with a new
-- file.

-- A merchant is a catalog key with a fixed stock container and one wallet
-- per currency. Merchants are seeded from the configuration and kept.
CREATE TABLE merchants (
    merchant_id TEXT PRIMARY KEY CHECK (length(merchant_id) BETWEEN 1 AND 48
        AND merchant_id GLOB '[a-z]*' AND merchant_id NOT GLOB '*[^a-z0-9._-]*'),
    created_at INTEGER NOT NULL
) STRICT;
CREATE TRIGGER merchants_fixed BEFORE UPDATE ON merchants
BEGIN SELECT RAISE(ABORT, 'merchants are fixed'); END;
CREATE TRIGGER merchants_kept BEFORE DELETE ON merchants
BEGIN SELECT RAISE(ABORT, 'merchants are kept'); END;

-- Stock containers: 0005 kept `merchant_id` without a foreign key and
-- blocked stock until this module. Replace that guard with one that needs
-- the merchant. `containers_owner_fixed` already keeps the owner fixed and
-- `merchants_kept` keeps the merchant, so the reference cannot dangle.
DROP TRIGGER containers_stock_needs_shop;
CREATE TRIGGER containers_stock_needs_merchant BEFORE INSERT ON containers
WHEN NEW.merchant_id IS NOT NULL
    AND NOT EXISTS (SELECT 1 FROM merchants WHERE merchant_id = NEW.merchant_id)
BEGIN SELECT RAISE(ABORT, 'a stock container needs its merchant'); END;

-- Merchant wallets: the owner column 0004 reserved for this module, a real
-- foreign key with an exactly-one-owner check. Existing character and
-- clearing wallets keep a NULL merchant and satisfy the check.
ALTER TABLE wallets ADD COLUMN merchant_id TEXT
    REFERENCES merchants (merchant_id) ON DELETE RESTRICT
    CHECK ((owner_kind = 'merchant') = (merchant_id IS NOT NULL));
CREATE UNIQUE INDEX wallets_one_per_merchant ON wallets (merchant_id, currency)
    WHERE owner_kind = 'merchant';
DROP TRIGGER wallets_merchant_reserved;
CREATE TRIGGER wallets_merchant_fixed BEFORE UPDATE OF merchant_id ON wallets
BEGIN SELECT RAISE(ABORT, 'wallet ownership and currency are fixed'); END;

-- Every version of every offer. A version's terms never change; new terms
-- need a new version. The optional policy is a group membership at a
-- minimum grade, optionally on duty with that group as primary.
CREATE TABLE offers (
    offer_id TEXT NOT NULL CHECK (length(offer_id) BETWEEN 1 AND 48
        AND offer_id GLOB '[a-z]*' AND offer_id NOT GLOB '*[^a-z0-9._-]*'),
    version INTEGER NOT NULL CHECK (version BETWEEN 1 AND 2147483647),
    merchant_id TEXT NOT NULL REFERENCES merchants (merchant_id) ON DELETE RESTRICT,
    item_id TEXT NOT NULL REFERENCES item_definitions (item_id) ON DELETE RESTRICT,
    unit_price INTEGER NOT NULL CHECK (unit_price BETWEEN 1 AND 9000000000000),
    currency TEXT NOT NULL CHECK (length(currency) = 3 AND currency NOT GLOB '*[^A-Z]*'),
    max_quantity INTEGER NOT NULL CHECK (max_quantity BETWEEN 1 AND 100),
    access TEXT NOT NULL CHECK (access IN ('remote')),
    group_id TEXT CHECK (group_id IS NULL OR (length(group_id) BETWEEN 1 AND 48
        AND group_id GLOB '[a-z]*' AND group_id NOT GLOB '*[^a-z0-9._-]*')),
    min_grade INTEGER CHECK (min_grade IS NULL OR min_grade BETWEEN 0 AND 255),
    on_duty INTEGER NOT NULL CHECK (on_duty IN (0, 1)),
    defined_at INTEGER NOT NULL,
    PRIMARY KEY (offer_id, version),
    CHECK ((group_id IS NULL) = (min_grade IS NULL)),
    CHECK (on_duty = 0 OR group_id IS NOT NULL)
) STRICT;
CREATE TRIGGER offers_immutable BEFORE UPDATE ON offers
BEGIN SELECT RAISE(ABORT, 'offer versions are immutable; publish a new version'); END;
CREATE TRIGGER offers_kept BEFORE DELETE ON offers
BEGIN SELECT RAISE(ABORT, 'offer versions are kept'); END;

-- At most one active version per offer: the key is the offer ID. Changing
-- the active version or retiring an offer is an audited catalog sync.
CREATE TABLE active_offers (
    offer_id TEXT PRIMARY KEY,
    version INTEGER NOT NULL,
    activated_at INTEGER NOT NULL,
    FOREIGN KEY (offer_id, version) REFERENCES offers (offer_id, version) ON DELETE RESTRICT
) STRICT;

-- One row per committed purchase. A sale's ledger transaction is a keyed
-- transfer (code 'transfer', reason 'sale') under the purchase's operation
-- key, so the immutable ledger keeps its shape; this row links that
-- transaction to its stock movement, offer version, buyer and merchant.
CREATE TABLE sales (
    ledger_id TEXT PRIMARY KEY REFERENCES ledger_transactions (ledger_id) ON DELETE RESTRICT,
    key_id INTEGER NOT NULL UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    movement_id INTEGER NOT NULL UNIQUE REFERENCES stock_movements (movement_id) ON DELETE RESTRICT,
    offer_id TEXT NOT NULL,
    offer_version INTEGER NOT NULL,
    merchant_id TEXT NOT NULL REFERENCES merchants (merchant_id) ON DELETE RESTRICT,
    buyer_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    quantity INTEGER NOT NULL CHECK (quantity BETWEEN 1 AND 100),
    total INTEGER NOT NULL CHECK (total BETWEEN 1 AND 9000000000000),
    sold_at INTEGER NOT NULL,
    FOREIGN KEY (offer_id, offer_version) REFERENCES offers (offer_id, version) ON DELETE RESTRICT
) STRICT;
CREATE INDEX sales_by_buyer ON sales (buyer_id);
CREATE INDEX sales_by_merchant ON sales (merchant_id);
CREATE INDEX sales_by_offer ON sales (offer_id, offer_version);
CREATE TRIGGER sales_append_only BEFORE UPDATE ON sales
BEGIN SELECT RAISE(ABORT, 'sales are append-only'); END;
CREATE TRIGGER sales_kept BEFORE DELETE ON sales
BEGIN SELECT RAISE(ABORT, 'sales are kept'); END;
