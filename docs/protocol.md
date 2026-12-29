# Adapter protocol

This is the private protocol between `fsx_core` and the core, wire version `1.0`. Gameplay resources use the [Lua SDK](scripting.md) instead.

## Transport

- One TCP connection on a loopback address, with TLS and certificates on both sides. Each side pins the other. ALPN is `fsx/1`.
- One adapter may be connected at a time.
- A frame is a four-byte big-endian length and that many bytes of UTF-8 JSON, one object per frame, at most 65,536 bytes.
- Parsers reject duplicate keys, invalid UTF-8, unknown fields, nesting deeper than 8 (10 in a frame of the core) and collections over 128 entries.

## Values

| Value | Form |
|---|---|
| Numbers | Integers from 0 to 2,147,483,647 |
| Amounts, revisions, sequences | Decimal strings without leading zeros |
| Positions | Decimal strings in metres, at most two decimals, within ±20,000 |
| Transient IDs | 1–64 ASCII letters, digits, `_` or `-` |
| Operation IDs | `op.<era>.<random>`, each part 32 lowercase hex digits |

## Session of a link

```mermaid
sequenceDiagram
    participant A as fsx_core
    participant C as fsx-server

    A->>C: connect (mutual TLS)
    A->>C: hello
    C-->>A: welcome
    A->>C: register (each resource)
    C-->>A: result
    A->>C: bind (each player)
    C-->>A: result
    A->>C: call character.select
    C-->>A: snapshot
    A->>C: installed
    C-->>A: result
    loop while linked
        A->>C: call
        C-->>A: changes and events
        C-->>A: result
    end
    C-->>A: draining (on stop)
```

1. The adapter sends `hello` with the world, wire versions, required modules and optional features.
2. The core answers `welcome` with the link ID, process epoch, open era, enabled modules and limits.
3. The adapter registers its resources and binds the connected players.
4. Each later frame carries `v`, `kind`, `epoch` and `linkId`. Requests add `requestId` and `budgetMs`.
5. When a link closes, its sessions end. Changes already sent have an unknown outcome until they are looked up.

## Frames

| Kind | Direction | Purpose |
|---|---|---|
| `register`, `retire` | to core | A resource instance starts or stops |
| `bind`, `close` | to core | A player connects or leaves |
| `call` | to core | An SDK method, with `operationId` when durable |
| `decided` | to core | [Quick calls](scripting.md#quick-calls): a change `fsx_core` already answered |
| `repair`, `installed` | to core | Ask for a fresh view; confirm that a view is in place |
| `snapshot` | to adapter | A complete player view |
| `changes` | to adapter | Changed view fields, in commit order |
| `containers`, `data`, `money`, `vehicles`, `identity` | to adapter | Events from a commit |
| `audit` | to adapter | Summaries for the log webhooks, if requested |
| `result` | to adapter | The `value` or `error` of a request |
| `draining` | to adapter | The core is stopping |
| `ping`, `pong` | both | Keep-alive |

The view changes and events of a call always precede its result. A result that changed the caller's view names the revision the adapter must install first (`requires`).

A `call` names the resource, its instance and usually a session. The core derives the actor from the session and never accepts one from the frame. Methods have the name of the SDK function without `FSX.`, for example `money.transfer`.

## Errors

An error has `code`, `message` and `retry`, and sometimes `retryAfterMs`. [Scripting](scripting.md#errors) lists the codes, and [`schemas/wire/codes.json`](../schemas/wire/codes.json) defines them. A framing, version or authentication error closes the link. An invalid call only fails that call.
