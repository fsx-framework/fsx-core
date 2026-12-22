-- SPDX-License-Identifier: GPL-3.0-only
-- 0011 money: account kinds, group accounts and the sink, budgeted pay,
-- payroll and invoices, and the BUDGET_EXCEEDED refusal. Applied migrations
-- are immutable: change the schema with a new file.
--
-- Wallets. A wallet now belongs to one of five owners:
--
--   character  character_id and an account kind   one per character and kind
--   group      group_id and an account kind       one per group account
--   merchant   merchant_id                        one per merchant (0006)
--   clearing   none                               issuance: never positive
--   sink       none                               charges: never negative
--
-- Character and group wallets may go negative down to their kind's
-- configured floor, which the executor enforces; the schema bounds them at
-- the stored balance limit either way. Every other rule of 0004 holds: a
-- balance equals its postings and changes only through guarded, posted
-- updates, and every currency's wallets sum to zero.
--
-- Kinds are configuration (`[economy.accounts.<kind>]`), so this step
-- cannot name them: every wallet from before it keeps a NULL kind and its
-- balance and postings untouched. The economy sync at `init`, `migrate
-- --apply` and `serve` then assigns `[economy] default_account` to each of
-- them in one audited transaction and records that kind as the world's
-- default in `economy_world`, which never changes afterwards. A kind is
-- assigned once; a new character or group wallet is born with its kind.
--
-- Ledger. A payroll run is one durable operation that posts one ledger
-- transaction per payment, so a keyed transaction is no longer unique per
-- key: `transfer` (every single-transaction command) stays one per key,
-- `payroll` may be many, `opening` keeps its grant key and no key.
--
-- SQLite cannot change columns or CHECKs in place, so `wallets`,
-- `ledger_transactions` and `operation_receipts` are rebuilt by its
-- documented procedure: the runner applies this step with foreign key
-- enforcement off and requires an empty `foreign_key_check` before
-- commit. Every row, ID and link is copied unchanged. The one trigger of
-- another table that reads the rebuilt tables, `ledger_entries_same_currency`,
-- is dropped first and recreated after; each rebuilt table's own triggers
-- and indexes are recreated with it.

DROP TRIGGER ledger_entries_same_currency;

CREATE TABLE wallets_v11 (
    wallet_id INTEGER PRIMARY KEY,
    owner_kind TEXT NOT NULL
        CHECK (owner_kind IN ('character', 'clearing', 'merchant', 'group', 'sink')),
    character_id TEXT REFERENCES characters (character_id) ON DELETE RESTRICT,
    merchant_id TEXT REFERENCES merchants (merchant_id) ON DELETE RESTRICT,
    -- No foreign key: a group definition without members may leave the
    -- configuration; the economy sync refuses that while its account holds
    -- money, so a wallet never strands a balance.
    group_id TEXT CHECK (group_id IS NULL OR (length(group_id) BETWEEN 1 AND 48
        AND group_id GLOB '[a-z]*' AND group_id NOT GLOB '*[^a-z0-9._-]*')),
    kind TEXT CHECK (kind IS NULL OR (length(kind) BETWEEN 1 AND 32
        AND kind GLOB '[a-z]*' AND kind NOT GLOB '*[^a-z0-9_]*')),
    currency TEXT NOT NULL CHECK (length(currency) = 3 AND currency NOT GLOB '*[^A-Z]*'),
    balance INTEGER NOT NULL,
    opened_at INTEGER NOT NULL,
    CHECK ((owner_kind = 'character') = (character_id IS NOT NULL)),
    CHECK ((owner_kind = 'merchant') = (merchant_id IS NOT NULL)),
    CHECK ((owner_kind = 'group') = (group_id IS NOT NULL)),
    CHECK (owner_kind IN ('character', 'group') OR kind IS NULL),
    CHECK (owner_kind NOT IN ('character', 'group')
        OR balance BETWEEN -9000000000000 AND 9000000000000),
    CHECK (owner_kind <> 'merchant' OR balance BETWEEN 0 AND 9000000000000),
    CHECK (owner_kind <> 'clearing' OR balance <= 0),
    CHECK (owner_kind <> 'sink' OR balance >= 0)
) STRICT;

INSERT INTO wallets_v11 (wallet_id, owner_kind, character_id, merchant_id, group_id, kind,
    currency, balance, opened_at)
SELECT wallet_id, owner_kind, character_id, merchant_id, NULL, NULL, currency, balance, opened_at
FROM wallets;

DROP TABLE wallets;
ALTER TABLE wallets_v11 RENAME TO wallets;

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

-- Only a balance changes, through guarded, posted updates; a wallet from
-- before kinds gets its kind once.
CREATE TRIGGER wallets_owner_fixed
BEFORE UPDATE OF wallet_id, owner_kind, character_id, merchant_id, group_id, currency, opened_at
ON wallets
BEGIN SELECT RAISE(ABORT, 'wallet ownership and currency are fixed'); END;
CREATE TRIGGER wallets_kind_assigned_once BEFORE UPDATE OF kind ON wallets
WHEN OLD.kind IS NOT NULL OR NEW.kind IS NULL
BEGIN SELECT RAISE(ABORT, 'a wallet keeps its account kind'); END;
CREATE TRIGGER wallets_born_with_kind BEFORE INSERT ON wallets
WHEN NEW.owner_kind IN ('character', 'group') AND NEW.kind IS NULL
BEGIN SELECT RAISE(ABORT, 'a new character or group wallet names its account kind'); END;
CREATE TRIGGER wallets_kept BEFORE DELETE ON wallets
BEGIN SELECT RAISE(ABORT, 'wallets are kept'); END;
CREATE TRIGGER wallets_open_at_zero BEFORE INSERT ON wallets
WHEN NEW.balance <> 0
BEGIN SELECT RAISE(ABORT, 'a wallet opens at zero'); END;

-- The world's default account kind: written once by the first economy
-- sync, never changed.
CREATE TABLE economy_world (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    default_kind TEXT NOT NULL CHECK (length(default_kind) BETWEEN 1 AND 32
        AND default_kind GLOB '[a-z]*' AND default_kind NOT GLOB '*[^a-z0-9_]*'),
    assigned_at INTEGER NOT NULL
) STRICT;
CREATE TRIGGER economy_world_fixed BEFORE UPDATE ON economy_world
BEGIN SELECT RAISE(ABORT, 'a world keeps its default account kind'); END;
CREATE TRIGGER economy_world_kept BEFORE DELETE ON economy_world
BEGIN SELECT RAISE(ABORT, 'a world keeps its default account kind'); END;
-- The default kind never goes negative, so `balance` keeps its meaning;
-- neither does a group account nor a wallet from before kinds.
CREATE TRIGGER wallets_default_kind_not_negative BEFORE UPDATE OF balance ON wallets
WHEN NEW.balance < 0 AND (NEW.owner_kind = 'group' OR (NEW.owner_kind = 'character'
    AND (NEW.kind IS NULL OR NEW.kind IS (SELECT default_kind FROM economy_world))))
BEGIN SELECT RAISE(ABORT, 'the default account kind never goes negative'); END;

CREATE TABLE ledger_transactions_v11 (
    ledger_id TEXT PRIMARY KEY CHECK (length(ledger_id) BETWEEN 1 AND 32),
    sequence INTEGER NOT NULL UNIQUE CHECK (sequence > 0),
    key_id INTEGER REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    grant_key TEXT UNIQUE CHECK (length(grant_key) BETWEEN 1 AND 160),
    code TEXT NOT NULL CHECK (code IN ('transfer', 'opening', 'payroll')),
    reason TEXT NOT NULL CHECK (length(reason) BETWEEN 1 AND 120),
    currency TEXT NOT NULL CHECK (length(currency) = 3 AND currency NOT GLOB '*[^A-Z]*'),
    created_at INTEGER NOT NULL,
    CHECK ((code = 'opening') = (grant_key IS NOT NULL)),
    CHECK ((code = 'opening') = (key_id IS NULL))
) STRICT;

INSERT INTO ledger_transactions_v11 (ledger_id, sequence, key_id, grant_key, code, reason,
    currency, created_at)
SELECT ledger_id, sequence, key_id, grant_key, code, reason, currency, created_at
FROM ledger_transactions;

DROP TABLE ledger_transactions;
ALTER TABLE ledger_transactions_v11 RENAME TO ledger_transactions;

CREATE UNIQUE INDEX ledger_transactions_one_transfer_per_key ON ledger_transactions (key_id)
    WHERE code = 'transfer';
CREATE INDEX ledger_transactions_by_key ON ledger_transactions (key_id);
CREATE TRIGGER ledger_transactions_immutable BEFORE UPDATE ON ledger_transactions
BEGIN SELECT RAISE(ABORT, 'ledger transactions are immutable'); END;
CREATE TRIGGER ledger_transactions_kept BEFORE DELETE ON ledger_transactions
BEGIN SELECT RAISE(ABORT, 'ledger transactions are kept'); END;

-- A posting is in its transaction's currency (0004, unchanged).
CREATE TRIGGER ledger_entries_same_currency BEFORE INSERT ON ledger_entries
WHEN (SELECT currency FROM wallets WHERE wallet_id = NEW.wallet_id)
    IS NOT (SELECT currency FROM ledger_transactions WHERE ledger_id = NEW.ledger_id)
BEGIN SELECT RAISE(ABORT, 'a posting must be in its transaction currency'); END;

-- Receipts gain the BUDGET_EXCEEDED refusal, rebuilt exactly as migration 9
-- left them, with every row and its pruned state.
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
    -- Set when the era was pruned: the body is gone, the links remain.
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

-- One row per committed `money.pay`: the resource's spending for its
-- rolling hourly budget, tied to its ledger transaction and receipt key.
CREATE TABLE money_payments (
    ledger_id TEXT PRIMARY KEY REFERENCES ledger_transactions (ledger_id) ON DELETE RESTRICT,
    key_id INTEGER NOT NULL UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    resource TEXT NOT NULL CHECK (length(resource) BETWEEN 1 AND 64),
    character_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    kind TEXT NOT NULL CHECK (length(kind) BETWEEN 1 AND 32),
    amount INTEGER NOT NULL CHECK (amount BETWEEN 1 AND 9000000000000),
    paid_at INTEGER NOT NULL
) STRICT;
CREATE INDEX money_payments_by_resource ON money_payments (resource, paid_at);
CREATE TRIGGER money_payments_append_only BEFORE UPDATE ON money_payments
BEGIN SELECT RAISE(ABORT, 'payments are append-only'); END;
CREATE TRIGGER money_payments_kept BEFORE DELETE ON money_payments
BEGIN SELECT RAISE(ABORT, 'payments are kept'); END;

-- One payroll run per interval start (Unix milliseconds), ever: the run's
-- operation key and committed receipt, and one row per payment, each with
-- its own ledger transaction (code `payroll`) under the run's key.
-- Skipped payments are audit events (`money.payroll.skipped`).
CREATE TABLE payroll_runs (
    interval_start INTEGER PRIMARY KEY,
    key_id INTEGER NOT NULL UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    source TEXT NOT NULL CHECK (source IN ('issuance', 'group')),
    ran_at INTEGER NOT NULL
) STRICT;
CREATE TABLE payroll_payments (
    ledger_id TEXT PRIMARY KEY REFERENCES ledger_transactions (ledger_id) ON DELETE RESTRICT,
    interval_start INTEGER NOT NULL REFERENCES payroll_runs (interval_start) ON DELETE RESTRICT,
    character_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    group_id TEXT NOT NULL CHECK (length(group_id) BETWEEN 1 AND 48),
    grade INTEGER NOT NULL CHECK (grade BETWEEN 0 AND 255),
    amount INTEGER NOT NULL CHECK (amount BETWEEN 1 AND 9000000000000),
    on_duty INTEGER NOT NULL CHECK (on_duty IN (0, 1)),
    UNIQUE (interval_start, character_id)
) STRICT;
CREATE TRIGGER payroll_runs_append_only BEFORE UPDATE ON payroll_runs
BEGIN SELECT RAISE(ABORT, 'payroll runs are append-only'); END;
CREATE TRIGGER payroll_runs_kept BEFORE DELETE ON payroll_runs
BEGIN SELECT RAISE(ABORT, 'payroll runs are kept'); END;
CREATE TRIGGER payroll_payments_append_only BEFORE UPDATE ON payroll_payments
BEGIN SELECT RAISE(ABORT, 'payroll payments are append-only'); END;
CREATE TRIGGER payroll_payments_kept BEFORE DELETE ON payroll_payments
BEGIN SELECT RAISE(ABORT, 'payroll payments are kept'); END;

-- Invoices: created open by `invoice.create`, closed once by
-- `invoice.pay` (with its ledger transaction) or `invoice.cancel`. A
-- recipient holds at most 50 open invoices.
CREATE TABLE invoices (
    invoice_id TEXT PRIMARY KEY CHECK (length(invoice_id) BETWEEN 4 AND 22
        AND invoice_id GLOB 'inv[1-9]*' AND substr(invoice_id, 4) NOT GLOB '*[^0-9]*'),
    sequence INTEGER NOT NULL UNIQUE CHECK (sequence > 0),
    key_id INTEGER NOT NULL UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    sender_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    group_id TEXT CHECK (group_id IS NULL OR (length(group_id) BETWEEN 1 AND 48
        AND group_id GLOB '[a-z]*' AND group_id NOT GLOB '*[^a-z0-9._-]*')),
    recipient_id TEXT NOT NULL REFERENCES characters (character_id) ON DELETE RESTRICT,
    amount INTEGER NOT NULL CHECK (amount BETWEEN 1 AND 9000000000000),
    currency TEXT NOT NULL CHECK (length(currency) = 3 AND currency NOT GLOB '*[^A-Z]*'),
    reason TEXT NOT NULL CHECK (length(reason) BETWEEN 1 AND 48),
    status TEXT NOT NULL CHECK (status IN ('open', 'paid', 'cancelled')),
    created_at INTEGER NOT NULL,
    closed_key_id INTEGER UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    ledger_id TEXT UNIQUE REFERENCES ledger_transactions (ledger_id) ON DELETE RESTRICT,
    closed_at INTEGER,
    CHECK (sender_id <> recipient_id),
    CHECK ((status = 'open') = (closed_key_id IS NULL)),
    CHECK ((status = 'open') = (closed_at IS NULL)),
    CHECK ((status = 'paid') = (ledger_id IS NOT NULL))
) STRICT;
CREATE INDEX invoices_by_recipient ON invoices (recipient_id, sequence);
CREATE INDEX invoices_by_sender ON invoices (sender_id, sequence);
CREATE INDEX invoices_open_by_recipient ON invoices (recipient_id) WHERE status = 'open';
CREATE TRIGGER invoices_born_open BEFORE INSERT ON invoices
WHEN NEW.status IS NOT 'open'
BEGIN SELECT RAISE(ABORT, 'an invoice is created open'); END;
CREATE TRIGGER invoices_open_bounded BEFORE INSERT ON invoices
WHEN (SELECT count(*) FROM invoices WHERE recipient_id = NEW.recipient_id AND status = 'open') >= 50
BEGIN SELECT RAISE(ABORT, 'a character holds at most 50 open invoices'); END;
CREATE TRIGGER invoices_close_once BEFORE UPDATE ON invoices
WHEN OLD.status IS NOT 'open' OR NEW.status IS 'open'
    OR NEW.invoice_id IS NOT OLD.invoice_id OR NEW.sequence IS NOT OLD.sequence
    OR NEW.key_id IS NOT OLD.key_id OR NEW.sender_id IS NOT OLD.sender_id
    OR NEW.group_id IS NOT OLD.group_id OR NEW.recipient_id IS NOT OLD.recipient_id
    OR NEW.amount IS NOT OLD.amount OR NEW.currency IS NOT OLD.currency
    OR NEW.reason IS NOT OLD.reason OR NEW.created_at IS NOT OLD.created_at
BEGIN SELECT RAISE(ABORT, 'an invoice closes once and keeps its terms'); END;
CREATE TRIGGER invoices_kept BEFORE DELETE ON invoices
BEGIN SELECT RAISE(ABORT, 'invoices are kept'); END;
