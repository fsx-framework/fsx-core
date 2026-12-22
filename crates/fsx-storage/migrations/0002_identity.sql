-- SPDX-License-Identifier: GPL-3.0-only
-- 0002 identity: accounts, their provider identifiers, characters, scoped
-- operation keys, terminal receipts and the audit journal. Applied migrations
-- are immutable: change the schema with a new file. Receipt pruning will need
-- a later migration that replaces the keep triggers with an audited,
-- backup-gated path.

CREATE TABLE accounts (
    account_id TEXT PRIMARY KEY CHECK (length(account_id) BETWEEN 1 AND 64),
    created_at INTEGER NOT NULL
) STRICT;

-- One unique provider and normalized identifier pair per account.
CREATE TABLE account_identifiers (
    provider TEXT NOT NULL CHECK (provider IN ('license')),
    identifier TEXT NOT NULL CHECK (length(identifier) = 40 AND identifier NOT GLOB '*[^0-9a-f]*'),
    account_id TEXT NOT NULL REFERENCES accounts (account_id) ON DELETE RESTRICT,
    bound_at INTEGER NOT NULL,
    PRIMARY KEY (provider, identifier)
) STRICT;
CREATE INDEX account_identifiers_by_account ON account_identifiers (account_id);

CREATE TABLE characters (
    character_id TEXT PRIMARY KEY CHECK (length(character_id) BETWEEN 1 AND 64),
    account_id TEXT NOT NULL REFERENCES accounts (account_id) ON DELETE RESTRICT,
    slot INTEGER NOT NULL CHECK (slot BETWEEN 1 AND 4),
    display_name TEXT NOT NULL CHECK (length(display_name) BETWEEN 1 AND 48),
    status TEXT NOT NULL CHECK (status IN ('active')),
    created_at INTEGER NOT NULL,
    UNIQUE (account_id, slot)
) STRICT;

-- The entire scoped key: actor kind, stable actor, verified resource, ID.
CREATE TABLE operation_keys (
    key_id INTEGER PRIMARY KEY,
    actor_kind TEXT NOT NULL CHECK (actor_kind IN ('account', 'character')),
    actor_id TEXT NOT NULL,
    resource TEXT NOT NULL CHECK (length(resource) BETWEEN 1 AND 64),
    operation_id TEXT NOT NULL CHECK (length(operation_id) = 68),
    UNIQUE (actor_kind, actor_id, resource, operation_id)
) STRICT;

-- One terminal record per scoped key. Immutable once written.
CREATE TABLE operation_receipts (
    key_id INTEGER PRIMARY KEY REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    era_id TEXT NOT NULL REFERENCES operation_eras (era_id) ON DELETE RESTRICT,
    command TEXT NOT NULL,
    command_version TEXT NOT NULL,
    intent TEXT,
    status TEXT NOT NULL CHECK (status IN ('committed', 'declined', 'cancelled')),
    reason TEXT CHECK (reason IN ('SLOT_TAKEN', 'POLICY_DENIED', 'STATE_CHANGED', 'LIMIT_EXCEEDED',
        'RECIPIENT_UNAVAILABLE', 'INSUFFICIENT_FUNDS', 'OFFER_CHANGED', 'OUT_OF_STOCK', 'NO_CAPACITY', 'CANCELLED')),
    result TEXT,
    sequence INTEGER NOT NULL UNIQUE CHECK (sequence > 0),
    completed_at INTEGER NOT NULL,
    CHECK ((status = 'committed' AND intent IS NOT NULL AND result IS NOT NULL AND reason IS NULL)
        OR (status = 'declined' AND intent IS NOT NULL AND result IS NULL AND reason IS NOT NULL)
        OR (status = 'cancelled' AND intent IS NULL AND result IS NULL AND reason = 'CANCELLED'))
) STRICT;

-- Append-only journal. Business events link to their receipt's sequence.
CREATE TABLE audit_events (
    event_id INTEGER PRIMARY KEY,
    sequence INTEGER REFERENCES operation_receipts (sequence) ON DELETE RESTRICT,
    action TEXT NOT NULL,
    subject TEXT,
    at INTEGER NOT NULL
) STRICT;
CREATE INDEX audit_events_by_sequence ON audit_events (sequence);

CREATE TRIGGER operation_receipts_immutable BEFORE UPDATE ON operation_receipts
BEGIN SELECT RAISE(ABORT, 'operation receipts are immutable'); END;
CREATE TRIGGER operation_receipts_kept BEFORE DELETE ON operation_receipts
BEGIN SELECT RAISE(ABORT, 'operation receipts are kept'); END;
CREATE TRIGGER operation_keys_immutable BEFORE UPDATE ON operation_keys
BEGIN SELECT RAISE(ABORT, 'operation keys are immutable'); END;
CREATE TRIGGER operation_keys_kept BEFORE DELETE ON operation_keys
BEGIN SELECT RAISE(ABORT, 'operation keys are kept'); END;
-- An account-link change is an audited offline procedure, never a plain
-- update.
CREATE TRIGGER account_identifiers_immutable BEFORE UPDATE ON account_identifiers
BEGIN SELECT RAISE(ABORT, 'account identifiers change only offline'); END;
CREATE TRIGGER account_identifiers_kept BEFORE DELETE ON account_identifiers
BEGIN SELECT RAISE(ABORT, 'account identifiers change only offline'); END;
CREATE TRIGGER accounts_kept BEFORE DELETE ON accounts
BEGIN SELECT RAISE(ABORT, 'accounts are kept'); END;
-- Character deletion and ownership transfer are deferred.
CREATE TRIGGER characters_owner_fixed BEFORE UPDATE OF account_id, character_id ON characters
BEGIN SELECT RAISE(ABORT, 'character ownership is fixed'); END;
CREATE TRIGGER characters_kept BEFORE DELETE ON characters
BEGIN SELECT RAISE(ABORT, 'characters are kept'); END;
CREATE TRIGGER audit_events_append_only BEFORE UPDATE ON audit_events
BEGIN SELECT RAISE(ABORT, 'audit events are append-only'); END;
CREATE TRIGGER audit_events_kept BEFORE DELETE ON audit_events
BEGIN SELECT RAISE(ABORT, 'audit events are kept'); END;
