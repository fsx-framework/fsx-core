# Storage

A world is one SQLite database, opened by one process that holds an exclusive lock. SQLite is built into the core; there is nothing to install.

| Setting | Value |
|---|---|
| Journal | WAL |
| `synchronous` | `FULL`: each commit is flushed to disk |
| Foreign keys | On |
| Tables | `STRICT`, with checks and triggers for the core invariants |

The core reads these settings back at start and refuses to run if they differ.

## Files

| File beside `storage.path` | Holds |
|---|---|
| `world.sqlite3`, `-wal`, `-shm` | The database. Keep the three together, and never copy them while the core runs. |
| `.lock` | The world lock |
| `.run.json` | When the last run started and stopped |
| `.pre-v<N>-<time>.snapshot` | The image taken before a migration |

## Operations and receipts

A durable call carries an operation ID, `op.<era>.<32 hex digits>`. It is unique per world, actor and resource. The actor is a character, an account (to create a character) or the resource itself.

| The core receives | It answers |
|---|---|
| A new ID | Runs the operation and stores a receipt |
| A known ID with the same input | The stored receipt; nothing runs |
| A known ID with different input | `ID_CONFLICT` |
| `operation.get` | The receipt, or `NO_RECEIPT` |
| `operation.resolve` | The receipt; or, for an ID it never saw, a `cancelled` receipt that stops a late original |

A receipt is `committed`, `declined` or `cancelled`. A declined operation changed nothing else.

## Eras

Operation IDs belong to an era, which keeps receipts bounded over the years.

```mermaid
stateDiagram-v2
    direction LR
    [*] --> Open: init, rotate or restore
    Open --> Sealed: era rotate or restore
    Sealed --> Pruned: era prune
```

| State | Meaning |
|---|---|
| Open | New operations run here. It continues across restarts. |
| Sealed | No new operations; receipts remain. `era rotate` seals the open era and opens the next, and a restore does the same. |
| Pruned | Receipt details are removed, at least seven days after sealing and only with a verified backup. Money and item history stays. |

An unknown ID in a closed era answers `HISTORY_UNAVAILABLE`. It never runs.

## Money and items

- Amounts are integers in minor units (cents). There is no floating point.
- Every ledger transaction balances to zero. New money comes from a clearing wallet, which `economy.clearing_floor` can bound.
- Every item movement records its item, quantity, source and destination, or the reason it entered or left the world.
- Slots, stack sizes and mass are checked in the same transaction as the move.
- Ledger, movement and audit rows are append-only.

`fsx-server reconcile` checks these rules over the whole world.

## Migrations

Schema changes are numbered SQL files in [`crates/fsx-storage/migrations`](../crates/fsx-storage/migrations), compiled into the core. The world records the checksum of each applied migration, and the core refuses a world whose history does not match, or one written by a newer release.

## Personal data

The database holds license identifiers, character details and hashed hardware tokens. Commands and logs never print raw identifiers; views give scripts a redacted account reference. Protect database files and backups accordingly.
