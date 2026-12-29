# Architecture

## Parts

| Part | Runs in | Job |
|---|---|---|
| Lua SDK | Each resource | The `FSX` table that scripts call |
| `fsx_core` | FXServer | Identifies the calling resource, serves cached reads, delivers events, holds the link to the core |
| `fsx-server` | Its own process | Decides and stores every change |
| World database | One SQLite file | The authoritative state |

FXServer never opens the database, and the core never runs scripts.

## Reads and writes

A **local read** such as `FSX.player` is answered in FXServer from the player's cached view, within the same call.

A **durable call** such as `FSX.money.transfer` goes through these steps:

```mermaid
sequenceDiagram
    participant R as Resource
    participant A as fsx_core
    participant C as fsx-server
    participant D as World database

    R->>A: call with an operation ID
    A->>C: checked call
    C->>C: grant, rate limits, input
    C->>D: begin, look up the operation ID
    alt already known
        D-->>C: stored receipt
    else new
        C->>D: change, ledger, audit, receipt
        C->>D: commit
        C-->>A: view changes, then events
    end
    C-->>A: receipt
    A-->>R: receipt
```

1. `fsx_core` checks the calling resource and the player's session and sends the call.
2. The core checks the grant, the rate limits and the input, and places the call in its queue.
3. The executor opens a transaction. It returns the stored receipt if it already knows the operation ID.
4. It reads the current state, applies the rules, and writes the change with its ledger or movement rows, an audit entry and a receipt.
5. After the commit it sends the changed view fields, then events, then the receipt.

A script therefore never sees a success that is not on disk, and its view already shows the change when the receipt arrives.

With [quick calls](scripting.md#quick-calls), `fsx_core` answers simple changes itself from the player's cached view and then sends them through the same steps, in the same order. Until the core has answered, it keeps them and sends them again after a lost link. The operation ID makes sure that each runs once.

## The executor

One thread owns the only write connection and runs commands in order. That rules out races between two resources that spend the same money or move the same item.

Three measures keep it fast under load:

- **Group commit.** Waiting commands share one disk flush. Each runs in its own savepoint, so one refusal does not affect the others. Replies wait for the shared commit.
- **Reads first.** Up to four waiting reads may pass a waiting write. Calls from the same player keep their order.
- **A waiting line.** Short bursts above the in-flight limits wait for a place within their time budget instead of being refused.

Every queue, buffer, page and rate has a configured or fixed limit.

## Sessions and views

A player who connects gets a session; choosing a character makes it ready. A handle to a session stops working when the player leaves or changes character, so a late callback cannot act for the wrong character.

A view holds the fields a server needs all the time: profile, job, groups, balance, accounts, inventory summary, statuses, session state and licenses. Each commit raises its revision. If the adapter misses a change it asks for a fresh snapshot.

## Modules

| Module | Requires | Provides |
|---|---|---|
| `identity` | | Accounts, characters, sessions, data stores, licenses, moderation. Always enabled. |
| `groups` | `identity` | Jobs, gangs, grades, duty |
| `economy` | `identity` | Accounts, transfers, payroll, invoices |
| `inventory` | `identity` | Items, bags, stashes, drops |
| `shop` | `economy`, `inventory` | Merchants and offers |
| `status` | `identity` | Needs such as hunger and thirst |
| `vehicles` | `identity` | Registered vehicles, keys, storage |

## Failure behavior

| Event | Result |
|---|---|
| A resource restarts | Its registrations end; stored state is unaffected |
| `fsx_core` restarts | Calls fail with `UNAVAILABLE` until it is back, and open durable calls return `OUTCOME_UNKNOWN`. Event handlers, commands and RPCs are registered again. Players choose their character again. Spawned vehicles stay linked. Open quick calls are kept in a file and sent at the next start. |
| The link drops | Players stay connected, calls fail with `UNAVAILABLE`, and `fsx_core` reconnects and rebinds everyone. Durable calls already sent return `OUTCOME_UNKNOWN`. |
| FXServer crashes | Committed work is safe. Quick calls not yet with the core are lost. |
| The core crashes | Committed work is safe. Work without an answer is settled by its operation ID. |
| The disk is nearly full | Changes are refused before they start |
| A commit fails, or stored data is inconsistent | The core stops rather than continue with uncertain state |
