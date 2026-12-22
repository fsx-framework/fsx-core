-- SPDX-License-Identifier: GPL-3.0-only
-- 0007 retention: pruned operation eras. Applied migrations are immutable:
-- change the schema with a new file.
--
-- An era moves only forward: open, then sealed, then pruned. Pruning
-- compacts the receipts of one sealed era: each keeps its scoped key, era,
-- command, status, reason, sequence and completion time, which are the
-- audit links (`audit_events.sequence` references the receipt), and loses
-- its body, the normalized intent and the result. Ledger, movement, sale
-- and group journal rows reference the permanent operation keys or audit
-- events, never a receipt body, so nothing cascades. A lookup of a pruned
-- receipt answers HISTORY_UNAVAILABLE and never executes.
--
-- SQLite cannot relax a CHECK constraint in place, so `operation_receipts`
-- is rebuilt. The runner applies this step with foreign key enforcement
-- off and requires an empty `foreign_key_check` before commit (SQLite's
-- documented rebuild procedure); no trigger or view outside the table
-- names it.

ALTER TABLE operation_eras ADD COLUMN pruned_at INTEGER
    CHECK ((state = 'pruned') = (pruned_at IS NOT NULL));

CREATE TABLE operation_receipts_v7 (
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
    -- Set when the era was pruned: the body is gone, the links remain.
    pruned_at INTEGER,
    CHECK (pruned_at IS NULL OR (intent IS NULL AND result IS NULL)),
    CHECK ((status = 'committed' AND reason IS NULL
            AND ((intent IS NOT NULL AND result IS NOT NULL) OR pruned_at IS NOT NULL))
        OR (status = 'declined' AND result IS NULL AND reason IS NOT NULL
            AND (intent IS NOT NULL OR pruned_at IS NOT NULL))
        OR (status = 'cancelled' AND intent IS NULL AND result IS NULL AND reason = 'CANCELLED'))
) STRICT;

INSERT INTO operation_receipts_v7 (key_id, era_id, command, command_version, intent, status,
    reason, result, sequence, completed_at)
SELECT key_id, era_id, command, command_version, intent, status, reason, result, sequence,
    completed_at
FROM operation_receipts;

DROP TABLE operation_receipts;
ALTER TABLE operation_receipts_v7 RENAME TO operation_receipts;

-- A new receipt is whole and belongs to the open era: an ID never executes
-- or settles outside the current era.
CREATE TRIGGER operation_receipts_open_era BEFORE INSERT ON operation_receipts
WHEN NEW.pruned_at IS NOT NULL
    OR (SELECT state FROM operation_eras WHERE era_id = NEW.era_id) IS NOT 'open'
BEGIN SELECT RAISE(ABORT, 'a new receipt is whole and in the open era'); END;

-- Immutable, except the one compaction a pruned era allows: drop the body,
-- stamp the era's prune time, keep every link.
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

-- Eras: born open, sealed once, pruned at least seven days after sealing.
-- The tool also checks the age and a verified backup; this is the floor.
CREATE TRIGGER operation_eras_born_open BEFORE INSERT ON operation_eras
WHEN NEW.state IS NOT 'open'
BEGIN SELECT RAISE(ABORT, 'an era is created open'); END;
CREATE TRIGGER operation_eras_forward BEFORE UPDATE ON operation_eras
WHEN NEW.era_id IS NOT OLD.era_id OR NEW.opened_at IS NOT OLD.opened_at
    OR NOT ((OLD.state = 'open' AND NEW.state = 'sealed')
        OR (OLD.state = 'sealed' AND NEW.state = 'pruned' AND NEW.sealed_at IS OLD.sealed_at
            AND NEW.pruned_at >= OLD.sealed_at + 604800))
BEGIN SELECT RAISE(ABORT, 'an era moves from open to sealed, and to pruned seven days later'); END;
CREATE TRIGGER operation_eras_kept BEFORE DELETE ON operation_eras
BEGIN SELECT RAISE(ABORT, 'operation eras are kept'); END;
