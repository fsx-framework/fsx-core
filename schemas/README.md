# Schemas

| File | Defines |
|---|---|
| [wire/codes.json](wire/codes.json) | Public error codes, their retry actions and receipt reasons |
| [wire/frames.schema.json](wire/frames.schema.json) | JSON Schema (Draft 2020-12) for wire 1.0 frame envelopes and value shapes |
| [wire/vectors.json](wire/vectors.json) | Canonical valid and invalid conformance vectors for wire 1.0 framing, strict JSON, and typed values |

The Rust, JavaScript and Lua implementations follow `wire/codes.json`. The core embeds the same set in `crates/fsx-types/src/codes.rs`. `crates/fsx-protocol/tests/wire_vectors.rs` verifies `wire/vectors.json` against `fsx-protocol` and `fsx-types` so external harnesses and companion tools can test against the exact same contract.
