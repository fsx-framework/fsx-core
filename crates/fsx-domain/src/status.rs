// SPDX-License-Identifier: GPL-3.0-only
//! Per-character needs such as hunger and thirst, and item use.
//!
//! Values are integers in thousandths of a point. Decay is never written by
//! a timer: a stored value, the millisecond it was stored at and whether
//! the character is selected derive the value at any later moment, clamped
//! to 0 and the maximum. [`current`] is that derivation and [`adjusted`]
//! applies a signed delta to it, clamped the same way. Both use checked
//! integer arithmetic in a type wide enough for every bound, so no input
//! can overflow, and decay never raises a value.
//!
//! [`UseItem`] plans `inventory.use` against one bag snapshot and
//! [`AdjustStatus`] is the `status.adjust` input; both form the canonical
//! tuples compared for receipt equality.

use crate::inventory::{Change, ContainerSlot, ContainerVersion, Contents, ItemId};
use crate::items::ItemInstanceId;
use fsx_types::ReceiptReason;
use std::fmt;

/// Thousandths per point.
pub const MILLI: i64 = 1_000;
/// Largest `max` a status may define, in whole points.
pub const MAX_POINTS: u32 = 1_000;
/// Largest stored value or delta, in thousandths: the widest full range.
pub const MAX_MILLI: i64 = MAX_POINTS as i64 * MILLI;
/// Milliseconds per hour: decay rates are per hour, times are in ms.
pub const MS_PER_HOUR: i64 = 3_600_000;
/// At most this many statuses are configured. The projected `status` field
/// and an item use's results stay bounded by it.
pub const MAX_STATUSES: usize = 16;
/// Units an item use may consume.
pub const MAX_CONSUME: u32 = 100;
/// The largest effect of one item use on one status, in whole points.
pub const MAX_EFFECT_POINTS: i64 = 1_000;
/// The longest `status.adjust` reason.
pub const MAX_REASON: usize = 48;
/// Command schema versions recorded in receipts.
pub const USE_VERSION: &str = "1.0";
pub const ADJUST_VERSION: &str = "1.0";
/// The stock movement reason of an item use: a removal with no destination.
pub const USED: &str = "item.used";

/// Why a status input or definition was refused before execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputError {
    Key,
    Max,
    Start,
    Decay,
    Consume,
    Effect,
    Effects,
    Delta,
    Reason,
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            InputError::Key => {
                "catalog key must be 1-48 lowercase letters, digits, dots, underscores or hyphens, starting with a letter"
            }
            InputError::Max => "max must be from 1 to 1000",
            InputError::Start => "start must be from 0 to max",
            InputError::Decay => "decay_per_hour must be from 0 to max",
            InputError::Consume => "consume must be from 0 to 100",
            InputError::Effect => "a status effect must be from -1000 to 1000 points",
            InputError::Effects => "a use names each status at most once, at most 16",
            InputError::Delta => {
                "delta must be a nonzero canonical signed decimal string of thousandths, at most 1000000"
            }
            InputError::Reason => "reason must be 1-48 characters of a-z 0-9 . _ -",
        })
    }
}

impl std::error::Error for InputError {}

/// A catalog key naming a status definition, by the item key rule.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StatusId(String);

impl StatusId {
    pub fn parse(text: &str) -> Result<StatusId, InputError> {
        // The same rule as an item key.
        ItemId::parse(text)
            .map(|_| StatusId(text.to_owned()))
            .map_err(|_| InputError::Key)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for StatusId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "StatusId({})", self.0)
    }
}

impl fmt::Display for StatusId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a definition fixes for derivation: the maximum and the hourly
/// decay, both in whole points, decay at most the maximum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StatusSpec {
    max: u32,
    decay_per_hour: u32,
}

impl StatusSpec {
    pub fn new(max: u32, decay_per_hour: u32) -> Result<StatusSpec, InputError> {
        if !(1..=MAX_POINTS).contains(&max) {
            return Err(InputError::Max);
        }
        if decay_per_hour > max {
            return Err(InputError::Decay);
        }
        Ok(StatusSpec {
            max,
            decay_per_hour,
        })
    }

    pub const fn max(self) -> u32 {
        self.max
    }

    pub const fn decay_per_hour(self) -> u32 {
        self.decay_per_hour
    }

    /// The maximum in thousandths.
    pub fn max_milli(self) -> i64 {
        i64::from(self.max) * MILLI
    }

    /// The hourly decay in thousandths.
    pub fn decay_milli(self) -> i64 {
        i64::from(self.decay_per_hour) * MILLI
    }
}

/// A configured status: its label, bounds and a new character's value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusDefinition {
    pub id: StatusId,
    pub label: crate::inventory::Label,
    pub spec: StatusSpec,
    /// A new character's value, in whole points, from 0 to `max`.
    pub start: u32,
}

impl StatusDefinition {
    pub fn new(
        id: StatusId,
        label: crate::inventory::Label,
        max: u32,
        start: u32,
        decay_per_hour: u32,
    ) -> Result<StatusDefinition, InputError> {
        let spec = StatusSpec::new(max, decay_per_hour)?;
        if start > max {
            return Err(InputError::Start);
        }
        Ok(StatusDefinition {
            id,
            label,
            spec,
            start,
        })
    }
}

/// One stored value: thousandths at `as_of_ms`, and whether decay runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stored {
    pub value_milli: i64,
    pub as_of_ms: i64,
    pub selected: bool,
}

/// The value at `now_ms`: the stored value, less the decay since `as_of_ms`
/// while selected, clamped to 0 and the maximum. Decay is rounded down to
/// whole thousandths; a time before `as_of_ms` (a clock step back) decays
/// nothing; a value can only fall.
pub fn current(spec: StatusSpec, stored: Stored, now_ms: i64) -> i64 {
    let max = spec.max_milli();
    let base = stored.value_milli.clamp(0, max);
    if !stored.selected {
        return base;
    }
    let elapsed = i128::from(now_ms)
        .checked_sub(i128::from(stored.as_of_ms))
        .filter(|e| *e > 0)
        .unwrap_or(0);
    // At most 1,000,000 x 2^64 ms: far inside i128. A failure would mean
    // more decay than any value holds, so it empties the value.
    let decayed = i128::from(spec.decay_milli())
        .checked_mul(elapsed)
        .and_then(|d| d.checked_div(i128::from(MS_PER_HOUR)));
    match decayed.and_then(|d| i128::from(base).checked_sub(d)) {
        Some(v) => i64::try_from(v.clamp(0, i128::from(max))).unwrap_or(0),
        None => 0,
    }
}

/// `value` changed by `delta_milli`, clamped to 0 and the maximum.
pub fn adjusted(spec: StatusSpec, value: i64, delta_milli: i64) -> i64 {
    let max = spec.max_milli();
    match value.checked_add(delta_milli) {
        Some(v) => v.clamp(0, max),
        // Only reachable far outside every bound: saturate by direction.
        None if delta_milli < 0 => 0,
        None => max,
    }
}

/// `[items.<id>.use]`: units removed per use and each status's change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemUse {
    consume: u32,
    /// Ordered by status ID, each at most once, in whole points.
    effects: Vec<(StatusId, i64)>,
}

impl ItemUse {
    pub fn new(consume: u32, mut effects: Vec<(StatusId, i64)>) -> Result<ItemUse, InputError> {
        if consume > MAX_CONSUME {
            return Err(InputError::Consume);
        }
        if effects
            .iter()
            .any(|(_, p)| !(-MAX_EFFECT_POINTS..=MAX_EFFECT_POINTS).contains(p))
        {
            return Err(InputError::Effect);
        }
        effects.sort_by(|a, b| a.0.cmp(&b.0));
        if effects.len() > MAX_STATUSES || effects.windows(2).any(|w| w[0].0 == w[1].0) {
            return Err(InputError::Effects);
        }
        Ok(ItemUse { consume, effects })
    }

    /// Units removed per use; 0: the item is not used up.
    pub const fn consume(&self) -> u32 {
        self.consume
    }

    /// Each status's change in whole points, ordered by status ID.
    pub fn effects(&self) -> &[(StatusId, i64)] {
        &self.effects
    }
}

/// Validated `inventory.use` input: use the item in `slot` of the actor's
/// bag, against `expected` version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UseItem {
    slot: ContainerSlot,
    item: ItemId,
    expected: ContainerVersion,
    instance: Option<ItemInstanceId>,
}

impl UseItem {
    pub fn new(slot: ContainerSlot, item: ItemId, expected: ContainerVersion) -> UseItem {
        UseItem {
            slot,
            item,
            expected,
            instance: None,
        }
    }

    /// Name the unique stack's instance: the slot must hold it.
    pub fn with_instance(mut self, instance: Option<ItemInstanceId>) -> UseItem {
        self.instance = instance;
        self
    }

    pub fn instance(&self) -> Option<&ItemInstanceId> {
        self.instance.as_ref()
    }

    pub fn slot(&self) -> ContainerSlot {
        self.slot
    }

    pub fn item(&self) -> &ItemId {
        &self.item
    }

    pub fn expected(&self) -> ContainerVersion {
        self.expected
    }

    /// The canonical tuple compared for receipt equality:
    /// command, schema version, then `slot, itemId, expectedVersion` with
    /// the version in its decimal string form, and `instanceId` last when
    /// given.
    pub fn intent(&self) -> String {
        let mut s = format!(
            "[\"inventory.use\",\"{USE_VERSION}\",{},\"{}\",\"{}\"",
            self.slot.get(),
            self.item.as_str(),
            self.expected
        );
        if let Some(i) = &self.instance {
            s.push_str(&format!(",\"{}\"", i.as_str()));
        }
        s.push(']');
        s
    }

    /// Decide against the bag's current `version` and `contents`, removing
    /// `consume` units. The first applicable business refusal wins: a
    /// stale version is `STATE_CHANGED`; a slot beyond the bag is
    /// `LIMIT_EXCEEDED`; a slot without the item is `STATE_CHANGED`, as for
    /// a move's source; fewer units than `consume` is `OUT_OF_STOCK`. On
    /// success returns the slot's change, or none when `consume` is 0.
    pub fn plan(
        &self,
        contents: &Contents,
        version: ContainerVersion,
        consume: u32,
    ) -> Result<Vec<Change>, ReceiptReason> {
        if version != self.expected {
            return Err(ReceiptReason::StateChanged);
        }
        if self.slot.get() > contents.limits().slot_limit() {
            return Err(ReceiptReason::LimitExceeded);
        }
        let Some(stack) = contents.stack(self.slot).filter(|s| s.item == self.item) else {
            return Err(ReceiptReason::StateChanged);
        };
        if self.instance.is_some() && stack.instance != self.instance {
            return Err(ReceiptReason::StateChanged);
        }
        let Some(left) = stack.quantity.checked_sub(consume) else {
            return Err(ReceiptReason::OutOfStock);
        };
        if consume == 0 {
            return Ok(Vec::new());
        }
        Ok(vec![Change {
            slot: self.slot,
            item: self.item.clone(),
            before: stack.quantity,
            after: left,
            instance: stack.instance.clone(),
        }])
    }
}

/// A `status.adjust` reason: 1–48 characters of `a-z 0-9 . _ -`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AdjustReason(String);

impl AdjustReason {
    pub fn parse(text: &str) -> Result<AdjustReason, InputError> {
        let b = text.as_bytes();
        let ok = !b.is_empty()
            && b.len() <= MAX_REASON
            && b.iter().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
            });
        if ok {
            Ok(AdjustReason(text.to_owned()))
        } else {
            Err(InputError::Reason)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A signed delta in thousandths from its canonical wire form: an optional
/// `-`, then digits without a leading zero. Nonzero, at most the widest full
/// range (1,000,000) either way; a status's own range is checked against
/// its definition.
pub fn parse_delta(text: &str) -> Result<i64, InputError> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let magnitude = fsx_types::num::parse_decimal("delta", digits, MAX_MILLI as u64)
        .map_err(|_| InputError::Delta)?;
    let magnitude = i64::try_from(magnitude).map_err(|_| InputError::Delta)?;
    if magnitude == 0 {
        return Err(InputError::Delta);
    }
    Ok(if negative { -magnitude } else { magnitude })
}

/// Validated `status.adjust` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdjustStatus {
    pub status: StatusId,
    /// Nonzero thousandths, at most 1,000,000 either way.
    pub delta_milli: i64,
    pub reason: AdjustReason,
}

impl AdjustStatus {
    /// The canonical tuple: command, schema version, then `statusId,
    /// delta, reason`, the delta as a JSON integer.
    pub fn intent(&self) -> String {
        format!(
            "[\"status.adjust\",\"{ADJUST_VERSION}\",\"{}\",{},\"{}\"]",
            self.status.as_str(),
            self.delta_milli,
            self.reason.as_str()
        )
    }

    /// Whether the delta is within `spec`'s full range.
    pub fn fits(&self, spec: StatusSpec) -> bool {
        self.delta_milli.unsigned_abs() <= spec.max_milli().unsigned_abs()
    }
}
