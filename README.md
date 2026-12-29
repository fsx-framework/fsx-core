<p align="center"><img src="assets/brand/fsx-logo.png" width="640" alt="FSX: Rust-powered FiveM framework"></p>

<p align="center">
  <a href="https://discord.gg/6qzN7UUNaG"><img src="https://img.shields.io/badge/Join_our_Discord-CB0219?style=for-the-badge&logo=discord&logoColor=white&labelColor=000000" height="36" alt="Join our Discord"></a>
</p>

<p align="center">
  <a href="https://github.com/fsx-framework/fsx-core/releases/latest"><img src="https://img.shields.io/badge/Release-v1.2.0-CB0219?style=flat-square&labelColor=000000" alt="Release: v1.2.0"></a>
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/Rust-1.89+-CB0219?style=flat-square&labelColor=000000&logo=rust&logoColor=white" alt="Rust: 1.89+"></a>
  <a href="https://docs.fivem.net/docs/"><img src="https://img.shields.io/badge/FiveM-cerulean-F40552?style=flat-square&labelColor=000000&logo=fivem&logoColor=white" alt="FiveM: cerulean"></a>
  <a href="docs/scripting.md"><img src="https://img.shields.io/badge/Lua-5.4-2C2D72?style=flat-square&labelColor=000000&logo=lua&logoColor=white" alt="Lua: 5.4"></a>
  <a href="docs/installation.md"><img src="https://img.shields.io/badge/Platform-Windows_%7C_Linux-555555?style=flat-square&labelColor=000000" alt="Platform: Windows and Linux"></a>
  <a href="LICENSE.md"><img src="https://img.shields.io/badge/License-GPL--3.0-555555?style=flat-square&labelColor=000000" alt="License: GPL-3.0"></a>
</p>

# FSX Core

FSX (Foundation Systems eXtended) is a server framework for FiveM roleplay servers. FSX Core keeps the state that matters, such as characters, money, items, groups and vehicles, in a Rust service that runs beside FXServer. Resources reach it through a Lua SDK.

- **Transactional.** Every change to money, items or ownership is one database transaction with a ledger or movement record, an audit entry and a receipt.
- **Safe to retry.** Each durable call carries an operation ID. Repeating a call returns the stored receipt and never applies the change twice.
- **Least privilege.** A resource can use only the capabilities, stashes, offers and hourly budgets the owner approved.
- **Fast reads.** Player data is served from memory inside FXServer. Only fresh reads and writes reach the core.
- **No database server.** One SQLite file per world, with online backups, verified restores and checksummed migrations.

## How it fits together

```mermaid
flowchart LR
    clients["Game clients"]

    subgraph fx["FXServer"]
        resources["Your resources<br/>Lua and the FSX SDK"]
        adapter["fsx_core<br/>adapter, cached views"]
    end

    subgraph core["fsx-server (Rust)"]
        executor["Ordered executor<br/>one transaction per change"]
        db[("SQLite world<br/>WAL")]
    end

    clients <--> resources
    resources <-->|SDK| adapter
    adapter <-->|mutual TLS| executor
    executor <--> db
```

## Requirements

| | |
|---|---|
| Operating system | Linux x86-64 with systemd, or Windows 10/11 or Server x64 |
| FXServer | A build with Node 22 and OneSync enabled |
| Disk | Local SSD storage; the core keeps 2 GiB free by default |
| To build | Rust, pinned in `rust-toolchain.toml` |

## Quick start

On Pterodactyl or Pelican, [FSX Starter](https://github.com/fsx-framework/fsx-starter) sets up the core and the FSX packages with one upload.

From source:

```sh
cargo build --release --locked -p fsx-server

mkdir -p ~/fsx/data
cp packaging/fsx.example.toml ~/fsx/fsx.toml
FSX=target/release/fsx-server

$FSX provision --config ~/fsx/fsx.toml   # core and adapter credentials
$FSX init      --config ~/fsx/fsx.toml   # an empty world
$FSX check     --config ~/fsx/fsx.toml   # validate everything
$FSX serve     --config ~/fsx/fsx.toml
```

Then copy `resources/fsx_core` into your server's resources and add to `server.cfg`:

```cfg
exec /home/you/fsx/credentials/demo-local/adapter/adapter.cfg
ensure fsx_core
```

[Installation](docs/installation.md) covers a production setup.

## A first command

```lua
-- fxmanifest.lua: server_script '@fsx_core/server/sdk.lua' before your own script
FSX.command('pay', function(ctx)
    local to = FSX.player(ctx.args.target.actor, 'profile')
    local id = to and FSX.operation.new(ctx.actor)
    if not id then return ctx.reply('Payments are not available right now.') end
    local receipt, err = FSX.money.transfer(ctx.actor,
        { toCharacterId = to.characterId, amount = tostring(ctx.args.amount), reason = 'gift' }, id)
    ctx.reply(receipt and receipt.status or err.code)
end, { args = { { name = 'target', type = 'player', self = false }, { name = 'amount', type = 'integer', min = 1 } } })
```

## Documentation

| Guide | For |
|---|---|
| [Installation](docs/installation.md) | Setting up a server on Linux or Windows |
| [Containers](docs/containers.md) | Pterodactyl, Pelican and Docker Compose |
| [Configuration](docs/configuration.md) | Every key of `fsx.toml` and every ConVar |
| [Operations](docs/operations.md) | Commands, backups, upgrades, credentials, monitoring |
| [Scripting](docs/scripting.md) | Writing resources with the Lua SDK |
| [Architecture](docs/architecture.md) | How the core works |
| [Storage](docs/storage.md) | Transactions, receipts, eras, schema |
| [Performance](docs/performance.md) | How fast calls are, and the two saving modes |
| [Protocol](docs/protocol.md) | The link between `fsx_core` and the core |

## Repository layout

| Path | Holds |
|---|---|
| `crates/fsx-types` | Identifiers, checked numbers, error codes |
| `crates/fsx-domain` | Pure gameplay rules, with no I/O |
| `crates/fsx-core` | The ordered executor, sessions and player views |
| `crates/fsx-storage` | SQLite storage, migrations, backups, integrity checks |
| `crates/fsx-protocol` | Strict JSON and framing |
| `crates/fsx-server` | The executable: configuration, link, operator commands |
| `resources/fsx_core` | The FiveM adapter and the Lua SDK |
| `resources/[fsx_examples]` | Small example resources |
| `schemas` | Error codes shared by the Rust, JavaScript and Lua code |
| `packaging` | Example configuration, systemd units, Windows tasks |
| `tools` | Release packaging and signing |

## Contributing and security

See [CONTRIBUTING.md](CONTRIBUTING.md). Ask questions and follow development on [Discord](https://discord.gg/6qzN7UUNaG). Report vulnerabilities privately, as [SECURITY.md](SECURITY.md) describes.

## License

The core and adapter are [GPL-3.0-only](LICENSES/GPL-3.0-only.txt). The Lua SDK, examples and tools are [Apache-2.0](LICENSES/Apache-2.0.txt). Documentation is [CC BY 4.0](LICENSES/CC-BY-4.0.txt). The FSX name and artwork are [reserved](assets/brand/README.md). [LICENSE.md](LICENSE.md) maps each component.

FSX is an independent project. It is not affiliated with Rockstar Games, Take-Two Interactive or Cfx.re.
