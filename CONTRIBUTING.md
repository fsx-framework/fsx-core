# Contributing

Open an issue before a large change, so the approach can be agreed first.

## Build

```sh
cargo build --locked
cargo fmt --all --check
cargo clippy --workspace --locked -- -D warnings
```

The toolchain is pinned in `rust-toolchain.toml`. To cross-build for Windows, install MinGW-w64 and add the `x86_64-pc-windows-gnu` target.

## Rules

- **Crate boundaries.** `fsx-types` depends on no other FSX crate, `fsx-domain` only on types. `fsx-core` never imports a storage driver. Only `fsx-server` knows the configuration, the operating system and the link.
- **No `unsafe`.** The workspace forbids it.
- **One transaction per operation.** A change to persistent state goes through the executor, with its receipt and audit row in the same transaction. No I/O, callback or script runs inside it.
- **Migrations are immutable.** Add a new numbered file; never edit a released one. Its checksum is verified at every start.
- **Validate at the boundary.** Unknown fields, keys and out-of-range values are refused, not ignored.
- **No private data in logs.** Raw licenses, IP addresses and tokens never appear in logs, events or error messages.
- Every source file starts with its SPDX license identifier.

## Pull requests

Keep each pull request to one change. Describe the behavior before and after, and how you checked it. Contributions are accepted under the license of the component they change ([LICENSE.md](LICENSE.md)).

## Releases

From a clean checkout of the release commit:

```sh
python3 tools/package.py --sign /path/to/release.key
```

This builds the Linux and Windows packages and the source archive in `dist/`, each with a SHA-256 checksum and a minisign signature that is verified against `packaging/minisign.pub`. `python3 tools/package.py --compare A B` checks that two builds of one commit differ only in their binaries. The signing key never enters the repository.
