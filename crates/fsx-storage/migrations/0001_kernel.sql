-- SPDX-License-Identifier: GPL-3.0-only
-- 0001 kernel: world identity, durable sequence and operation eras. Applied
-- migrations are immutable: change the schema with a new file.

CREATE TABLE world (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    world_id TEXT NOT NULL CHECK (length(world_id) BETWEEN 1 AND 63),
    created_at INTEGER NOT NULL,
    last_sequence INTEGER NOT NULL DEFAULT 0 CHECK (last_sequence >= 0)
) STRICT;

CREATE TABLE operation_eras (
    era_id TEXT PRIMARY KEY CHECK (length(era_id) = 32),
    state TEXT NOT NULL CHECK (state IN ('open', 'sealed', 'pruned')),
    opened_at INTEGER NOT NULL,
    sealed_at INTEGER,
    CHECK ((state = 'open') = (sealed_at IS NULL))
) STRICT;

CREATE UNIQUE INDEX operation_eras_one_open ON operation_eras (state) WHERE state = 'open';
