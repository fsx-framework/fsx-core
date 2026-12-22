-- SPDX-License-Identifier: GPL-3.0-only
-- 0017 resource invoices: an invoice a resource issues itself with
-- `invoice.createAny` (rent, a scripted fine). It has no sending character:
-- `issuer` names the resource and `from_label` the text players see. Paid
-- like any invoice by its recipient, into the group account it names or,
-- without one, the sink; cancelled only by its issuer with
-- `invoice.cancelAny`. SQLite cannot relax a NOT NULL or a CHECK in place, so
-- `invoices` is rebuilt; no table references it.

CREATE TABLE invoices_v17 (
    invoice_id TEXT PRIMARY KEY CHECK (length(invoice_id) BETWEEN 4 AND 22
        AND invoice_id GLOB 'inv[1-9]*' AND substr(invoice_id, 4) NOT GLOB '*[^0-9]*'),
    sequence INTEGER NOT NULL UNIQUE CHECK (sequence > 0),
    key_id INTEGER NOT NULL UNIQUE REFERENCES operation_keys (key_id) ON DELETE RESTRICT,
    sender_id TEXT REFERENCES characters (character_id) ON DELETE RESTRICT,
    issuer TEXT CHECK (issuer IS NULL OR (length(issuer) BETWEEN 1 AND 64
        AND issuer NOT GLOB '*[^A-Za-z0-9_-]*')),
    from_label TEXT CHECK (from_label IS NULL OR (length(from_label) BETWEEN 1 AND 64
        AND from_label NOT GLOB '*["\]*')),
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
    -- From a character or from a resource, never both; a resource's has a label.
    CHECK ((sender_id IS NULL) = (issuer IS NOT NULL)),
    CHECK ((issuer IS NULL) = (from_label IS NULL)),
    CHECK (sender_id IS NULL OR sender_id <> recipient_id),
    CHECK ((status = 'open') = (closed_key_id IS NULL)),
    CHECK ((status = 'open') = (closed_at IS NULL)),
    CHECK ((status = 'paid') = (ledger_id IS NOT NULL))
) STRICT;

INSERT INTO invoices_v17 (invoice_id, sequence, key_id, sender_id, issuer, from_label, group_id,
    recipient_id, amount, currency, reason, status, created_at, closed_key_id, ledger_id, closed_at)
SELECT invoice_id, sequence, key_id, sender_id, NULL, NULL, group_id,
    recipient_id, amount, currency, reason, status, created_at, closed_key_id, ledger_id, closed_at
FROM invoices;

DROP TABLE invoices;
ALTER TABLE invoices_v17 RENAME TO invoices;

CREATE INDEX invoices_by_recipient ON invoices (recipient_id, sequence);
CREATE INDEX invoices_by_sender ON invoices (sender_id, sequence);
CREATE INDEX invoices_by_issuer ON invoices (issuer, sequence) WHERE issuer IS NOT NULL;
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
    OR NEW.issuer IS NOT OLD.issuer OR NEW.from_label IS NOT OLD.from_label
    OR NEW.group_id IS NOT OLD.group_id OR NEW.recipient_id IS NOT OLD.recipient_id
    OR NEW.amount IS NOT OLD.amount OR NEW.currency IS NOT OLD.currency
    OR NEW.reason IS NOT OLD.reason OR NEW.created_at IS NOT OLD.created_at
BEGIN SELECT RAISE(ABORT, 'an invoice closes once and keeps its terms'); END;
CREATE TRIGGER invoices_kept BEFORE DELETE ON invoices
BEGIN SELECT RAISE(ABORT, 'invoices are kept'); END;
