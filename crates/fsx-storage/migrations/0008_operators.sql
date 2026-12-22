-- SPDX-License-Identifier: GPL-3.0-only
-- 0008 operators: who ran each offline grant. Applied migrations are
-- immutable: change the schema with a new file.
--
-- `money open`, `groups grant`, `inventory issue` and `shop stock` name
-- their operator, a short handle such as `alice`, in the audit event they
-- write. The column belongs to the append-only audit row, so the
-- immutability triggers of migration 2 cover it unchanged. Events written
-- before this step have no operator; from this step on, an offline grant
-- without one is refused by the schema itself. The operator is never part
-- of a grant key: a repeated grant answers with the original record.

ALTER TABLE audit_events ADD COLUMN operator TEXT
    CHECK (operator IS NULL OR (length(operator) BETWEEN 1 AND 32
        AND operator GLOB '[a-z]*' AND operator GLOB '*[a-z0-9]'
        AND operator NOT GLOB '*[^a-z0-9._-]*'));

CREATE TRIGGER audit_events_operator_named BEFORE INSERT ON audit_events
WHEN NEW.operator IS NULL AND NEW.action IN
    ('money.opening', 'groups.grant', 'inventory.issue.committed', 'shop.stock.committed')
BEGIN SELECT RAISE(ABORT, 'an offline grant names its operator'); END;
