// SPDX-License-Identifier: GPL-3.0-only
//! FSX wire 1.0: strict JSON objects in length-prefixed frames, read into
//! checked `fsx-types` values. A wire record never carries a trusted context;
//! the server maps validated input to core commands.

pub mod fields;
pub mod frame;
pub mod json;

pub use fields::{FieldError, FromWire, field, only, optional};
pub use frame::{Decoder, FrameError, encode};
pub use json::{JsonError, Limits, Object, Value, WIRE, parse_object};

/// Largest frame payload before negotiation.
pub const MAX_FRAME: usize = 65_536;
