-- SPDX-License-Identifier: GPL-3.0-only
-- 0004 economy: wallets, ledger transactions and their postings. Integer
-- minor units only. Every ledger transaction has at least two nonzero
-- postings in its own currency that sum to zero; a wallet's balance equals
-- all of its postings. The executor checks both before commit and `fsx-server
-- reconcile` rechecks them. Applied migrations are immutable: change the
-- schema with a new file.

-- One owner per wallet. A character wallet references its character. The
-- clearing wallet is the controlled issuance owner: one per currency, the
-- only wallet that may go negative (the configured floor is enforced by the
-- opening tool), and never positive, since every other balance is at least
-- zero and all balances of a currency sum to zero. 'merchant' is reserved
-- for the shop module, which adds its owner column and lifts the guard below.
CREATE TABLE wallets (
    wallet_id INTEGER PRIMARY KEY,
    owner_kind TEXT NOT NULL CHECK (owner_kind IN ('character', 'clearing', 'merchant')),
    character_id TEXT REFERENCES characters (character_id) ON DELETE RESTRICT,
    currency TEXT NOT NULL CHECK (length(currency) = 3 AND currency NOT GLOB '*[^A-Z]*'),
    balance INTEGER NOT NULL,
    opened_at INTEGER NOT NULL,
    CHECK ((owner_kind = 'character') = (character_id IS NOT NULL)),
    CHECK (owner_kind = 'clearing' OR balance BETWEEN 0 AND 9000000000000),
    CHECK (owner_kind <> 'clearing' OR balance <= 0)
) STRICT;
CREATE UNIQUE INDEX wallets_one_per_character ON wallets (character_id, currency)
    WHERE owner_kind = 'character';
CREATE UNIQUE INDEX wallets_one_clearing ON wallets (currency) WHERE owner_kind = 'clearing';

-- A transfer links its scoped operation key; an opening links its stable
-- per-character grant key. Each allocates one durable sequence.
CREATE TABLE ledger_transactions (
    ledger_id TEXT PRIMARY KEY CHECK (length(ledger_id) BETWEEN 1 AND 32),
    sequence INTEGER NOT NULL UNIQUE CHECK (sequence > 0),
    key_id INTEGER UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    grant_key TEXT UNIQUE CHECK (length(grant_key) BETWEEN 1 AND 160),
    code TEXT NOT NULL CHECK (code IN ('transfer', 'opening')),
    reason TEXT NOT NULL CHECK (length(reason) BETWEEN 1 AND 120),
    currency TEXT NOT NULL CHECK (length(currency) = 3 AND currency NOT GLOB '*[^A-Z]*'),
    created_at INTEGER NOT NULL,
    CHECK ((code = 'transfer') = (key_id IS NOT NULL)),
    CHECK ((code = 'opening') = (grant_key IS NOT NULL))
) STRICT;

CREATE TABLE ledger_entries (
    ledger_id TEXT NOT NULL REFERENCES ledger_transactions (ledger_id) ON DELETE RESTRICT,
    line INTEGER NOT NULL CHECK (line BETWEEN 1 AND 16),
    wallet_id INTEGER NOT NULL REFERENCES wallets (wallet_id) ON DELETE RESTRICT,
    amount INTEGER NOT NULL CHECK (amount <> 0 AND amount BETWEEN -9000000000000 AND 9000000000000),
    PRIMARY KEY (ledger_id, line)
) STRICT;
CREATE INDEX ledger_entries_by_wallet ON ledger_entries (wallet_id, ledger_id);

-- A posting is in its transaction's currency.
CREATE TRIGGER ledger_entries_same_currency BEFORE INSERT ON ledger_entries
WHEN (SELECT currency FROM wallets WHERE wallet_id = NEW.wallet_id)
    IS NOT (SELECT currency FROM ledger_transactions WHERE ledger_id = NEW.ledger_id)
BEGIN SELECT RAISE(ABORT, 'a posting must be in its transaction currency'); END;

-- Financial history is immutable; corrections are new balanced transactions.
CREATE TRIGGER ledger_transactions_immutable BEFORE UPDATE ON ledger_transactions
BEGIN SELECT RAISE(ABORT, 'ledger transactions are immutable'); END;
CREATE TRIGGER ledger_transactions_kept BEFORE DELETE ON ledger_transactions
BEGIN SELECT RAISE(ABORT, 'ledger transactions are kept'); END;
CREATE TRIGGER ledger_entries_immutable BEFORE UPDATE ON ledger_entries
BEGIN SELECT RAISE(ABORT, 'ledger entries are immutable'); END;
CREATE TRIGGER ledger_entries_kept BEFORE DELETE ON ledger_entries
BEGIN SELECT RAISE(ABORT, 'ledger entries are kept'); END;
-- Only a balance changes, and only through guarded, posted updates.
CREATE TRIGGER wallets_owner_fixed
BEFORE UPDATE OF wallet_id, owner_kind, character_id, currency, opened_at ON wallets
BEGIN SELECT RAISE(ABORT, 'wallet ownership and currency are fixed'); END;
CREATE TRIGGER wallets_kept BEFORE DELETE ON wallets
BEGIN SELECT RAISE(ABORT, 'wallets are kept'); END;
CREATE TRIGGER wallets_merchant_reserved BEFORE INSERT ON wallets
WHEN NEW.owner_kind = 'merchant'
BEGIN SELECT RAISE(ABORT, 'merchant wallets need the shop module'); END;
