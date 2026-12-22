// SPDX-License-Identifier: GPL-3.0-only
//! Stack inventory.
//!
//! Fungible stacks sit in numbered slots of a container. Item definitions fix
//! unit mass and stack limit. [`Contents::place`] and [`Contents::remove`] are
//! whole-or-nothing plans over one container snapshot, shared by
//! `inventory.move`, operator issuance and the shop checkout: removal takes
//! from ascending slots; placement fills compatible partial stacks in
//! ascending slot order, then empty slots in ascending order, and checks the
//! final slots and mass. All arithmetic is checked; a plan never exceeds a
//! limit.

use crate::items::ItemInstanceId;
use fsx_types::num::{MAX_DECIMAL, parse_decimal};
use fsx_types::{Quantity, ReceiptReason};
use std::fmt;

/// Most slots in one container.
pub const MAX_SLOTS: u32 = 64;
/// Largest stack limit an item may define.
pub const MAX_STACK: u32 = 100;
/// Largest container mass limit, and the largest unit mass, in grams.
pub const MAX_MASS_G: u32 = 1_000_000;
/// Catalog key length.
pub const MAX_KEY: usize = 48;
pub const MAX_LABEL_CHARS: usize = 48;
pub const MAX_LABEL_BYTES: usize = 192;
pub const MAX_NOTE_CHARS: usize = 96;
pub const MAX_NOTE_BYTES: usize = 384;
/// Command schema versions recorded in receipts.
pub const MOVE_VERSION: &str = "1.0";
pub const ISSUE_VERSION: &str = "1.0";

/// Why an inventory input or definition was refused before execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputError {
    Key,
    Label,
    Note,
    Slot,
    SameSlot,
    Version,
    UnitMass,
    StackLimit,
    SlotLimit,
    MassLimit,
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            InputError::Key => {
                "catalog key must be 1-48 lowercase letters, digits, dots, underscores or hyphens, starting with a letter"
            }
            InputError::Label => "label must be 1-48 trimmed characters without control characters",
            InputError::Note => "reason must be 1-96 trimmed characters without control characters",
            InputError::Slot => "slot must be from 1 to 64",
            InputError::SameSlot => "fromSlot and toSlot must differ",
            InputError::Version => "version must be a positive canonical decimal string",
            InputError::UnitMass => "mass_g must be from 1 to 1000000",
            InputError::StackLimit => "stack_limit must be from 1 to 100",
            InputError::SlotLimit => "slot_limit must be from 1 to 64",
            InputError::MassLimit => "mass_limit_g must be from 1 to 1000000",
        })
    }
}

impl std::error::Error for InputError {}

/// A catalog key naming an item definition: 1–48 lowercase ASCII letters,
/// digits, dots, underscores or hyphens, starting with a letter. No implied
/// hierarchy.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ItemId(String);

impl ItemId {
    pub fn parse(text: &str) -> Result<ItemId, InputError> {
        let b = text.as_bytes();
        let ok = !b.is_empty()
            && b.len() <= MAX_KEY
            && b[0].is_ascii_lowercase()
            && b.iter().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
            });
        if ok {
            Ok(ItemId(text.to_owned()))
        } else {
            Err(InputError::Key)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ItemId({})", self.0)
    }
}

impl fmt::Display for ItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Trimmed, bounded text without control characters.
fn bounded_text(text: &str, chars: usize, bytes: usize) -> bool {
    !text.is_empty()
        && text.trim() == text
        && text.len() <= bytes
        && text.chars().count() <= chars
        && !text.chars().any(char::is_control)
}

/// An item's display label. Mutable presentation: a change advances the
/// definition version but never affects stock.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Label(String);

impl Label {
    pub fn parse(text: &str) -> Result<Label, InputError> {
        if bounded_text(text, MAX_LABEL_CHARS, MAX_LABEL_BYTES) {
            Ok(Label(text.to_owned()))
        } else {
            Err(InputError::Label)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The operator's reason for an issuance. Part of its stable grant key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Note(String);

impl Note {
    pub fn parse(text: &str) -> Result<Note, InputError> {
        if bounded_text(text, MAX_NOTE_CHARS, MAX_NOTE_BYTES) {
            Ok(Note(text.to_owned()))
        } else {
            Err(InputError::Note)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A slot number in a container: 1–64. A container's own slot limit may be
/// lower; that is checked against its stored limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContainerSlot(u32);

impl ContainerSlot {
    pub fn new(n: u32) -> Result<ContainerSlot, InputError> {
        if (1..=MAX_SLOTS).contains(&n) {
            Ok(ContainerSlot(n))
        } else {
            Err(InputError::Slot)
        }
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

/// A container version. Independent of view revisions; advances once per
/// changed container per transaction. A decimal string on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContainerVersion(u64);

impl ContainerVersion {
    pub const FIRST: ContainerVersion = ContainerVersion(1);

    pub fn new(n: u64) -> Result<ContainerVersion, InputError> {
        if (1..=MAX_DECIMAL).contains(&n) {
            Ok(ContainerVersion(n))
        } else {
            Err(InputError::Version)
        }
    }

    /// From the canonical decimal wire form.
    pub fn parse(text: &str) -> Result<ContainerVersion, InputError> {
        let n = parse_decimal("version", text, MAX_DECIMAL).map_err(|_| InputError::Version)?;
        ContainerVersion::new(n)
    }

    pub const fn get(self) -> u64 {
        self.0
    }

    /// The version after one change, or `None` at the limit.
    pub fn next(self) -> Option<ContainerVersion> {
        ContainerVersion::new(self.0.checked_add(1)?).ok()
    }
}

impl fmt::Display for ContainerVersion {
    /// The canonical decimal wire form.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// What an item definition fixes for its stock: unit mass, stack limit and
/// whether each unit is a unique instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ItemSpec {
    mass_g: u32,
    stack_limit: u32,
    unique: bool,
}

impl ItemSpec {
    pub fn new(mass_g: u32, stack_limit: u32) -> Result<ItemSpec, InputError> {
        if !(1..=MAX_MASS_G).contains(&mass_g) {
            return Err(InputError::UnitMass);
        }
        if !(1..=MAX_STACK).contains(&stack_limit) {
            return Err(InputError::StackLimit);
        }
        Ok(ItemSpec {
            mass_g,
            stack_limit,
            unique: false,
        })
    }

    /// A unique item: every unit is an instance in a stack of one.
    pub fn unique(mass_g: u32) -> Result<ItemSpec, InputError> {
        let spec = ItemSpec::new(mass_g, 1)?;
        Ok(ItemSpec {
            unique: true,
            ..spec
        })
    }

    pub const fn mass_g(self) -> u32 {
        self.mass_g
    }

    pub const fn stack_limit(self) -> u32 {
        self.stack_limit
    }

    /// Each unit is an instance with an ID and metadata.
    pub const fn is_unique(self) -> bool {
        self.unique
    }
}

/// A configured item definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemDefinition {
    pub id: ItemId,
    pub label: Label,
    pub spec: ItemSpec,
}

/// A container's bounds: 1–64 slots and a positive mass limit of at most
/// 1,000,000 g.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ContainerLimits {
    slot_limit: u32,
    mass_limit_g: u32,
}

impl ContainerLimits {
    pub fn new(slot_limit: u32, mass_limit_g: u32) -> Result<ContainerLimits, InputError> {
        if !(1..=MAX_SLOTS).contains(&slot_limit) {
            return Err(InputError::SlotLimit);
        }
        if !(1..=MAX_MASS_G).contains(&mass_limit_g) {
            return Err(InputError::MassLimit);
        }
        Ok(ContainerLimits {
            slot_limit,
            mass_limit_g,
        })
    }

    pub const fn slot_limit(self) -> u32 {
        self.slot_limit
    }

    pub const fn mass_limit_g(self) -> u32 {
        self.mass_limit_g
    }

    fn holds(self, slot: ContainerSlot) -> bool {
        slot.get() <= self.slot_limit
    }
}

/// The configured catalog: item definitions by key and the limits of each
/// new character's bag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Catalog {
    pub bag: ContainerLimits,
    /// Sorted by key, keys unique.
    pub items: Vec<ItemDefinition>,
}

/// One stack in a container snapshot, with its item's current spec. A
/// unique item's stack holds exactly one instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stack {
    pub slot: ContainerSlot,
    pub item: ItemId,
    pub quantity: u32,
    pub spec: ItemSpec,
    pub instance: Option<ItemInstanceId>,
}

/// Why stored contents could not be accepted: an integrity problem.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Corrupt(pub &'static str);

/// A validated snapshot of one container: stacks in strictly ascending slot
/// order, each within its slot, stack and mass limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Contents {
    limits: ContainerLimits,
    stacks: Vec<Stack>,
    mass_g: u64,
}

/// One slot's planned change. `before` or `after` is 0 for an empty slot.
/// A unique stack's change names its instance, which moves with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub slot: ContainerSlot,
    pub item: ItemId,
    pub before: u32,
    pub after: u32,
    pub instance: Option<ItemInstanceId>,
}

impl Contents {
    /// Accept stored stacks. Refuses unordered or duplicate slots, empty or
    /// oversized stacks, slots beyond the limit, mass above the limit, and
    /// a unique item's stack without exactly its own instance (or a
    /// fungible one with an instance).
    pub fn new(limits: ContainerLimits, stacks: Vec<Stack>) -> Result<Contents, Corrupt> {
        let mut mass: u64 = 0;
        let mut last = 0;
        let mut instances = std::collections::BTreeSet::new();
        for s in &stacks {
            if s.spec.is_unique() != s.instance.is_some() {
                return Err(Corrupt("a stack's instance does not match its item"));
            }
            if let Some(i) = &s.instance
                && !instances.insert(i)
            {
                return Err(Corrupt("an instance is held twice"));
            }
            if s.slot.get() <= last {
                return Err(Corrupt("stack slots are not strictly ascending"));
            }
            last = s.slot.get();
            if !limits.holds(s.slot) {
                return Err(Corrupt("a stack is beyond the container's slot limit"));
            }
            if s.quantity == 0 || s.quantity > s.spec.stack_limit {
                return Err(Corrupt("a stack quantity is outside its item's limit"));
            }
            mass = u64::from(s.quantity)
                .checked_mul(u64::from(s.spec.mass_g))
                .and_then(|m| mass.checked_add(m))
                .ok_or(Corrupt("container mass overflow"))?;
        }
        if mass > u64::from(limits.mass_limit_g) {
            return Err(Corrupt("container mass exceeds its limit"));
        }
        Ok(Contents {
            limits,
            stacks,
            mass_g: mass,
        })
    }

    pub fn limits(&self) -> ContainerLimits {
        self.limits
    }

    pub fn stacks(&self) -> &[Stack] {
        &self.stacks
    }

    /// Total mass in grams.
    pub fn mass_g(&self) -> u64 {
        self.mass_g
    }

    pub fn stack(&self, slot: ContainerSlot) -> Option<&Stack> {
        self.stacks.iter().find(|s| s.slot == slot)
    }

    /// Units of `item` across all stacks.
    pub fn units(&self, item: &ItemId) -> u64 {
        self.stacks
            .iter()
            .filter(|s| s.item == *item)
            .map(|s| u64::from(s.quantity))
            .sum()
    }

    /// Plan placing `quantity` units of `item`: fill compatible partial
    /// stacks in ascending slot order, then empty slots in ascending order.
    /// The whole quantity fits within the slot and mass limits, or the plan
    /// is refused with `NO_CAPACITY` and nothing changes.
    ///
    /// Fungible items only: a unique item's units are instances, placed
    /// with [`Contents::place_instances`]; asked here, nothing fits.
    pub fn place(
        &self,
        item: &ItemId,
        spec: ItemSpec,
        quantity: u32,
    ) -> Result<Vec<Change>, ReceiptReason> {
        if spec.is_unique() {
            return Err(ReceiptReason::NoCapacity);
        }
        let added = u64::from(quantity)
            .checked_mul(u64::from(spec.mass_g))
            .and_then(|m| m.checked_add(self.mass_g))
            .ok_or(ReceiptReason::NoCapacity)?;
        if quantity == 0 || added > u64::from(self.limits.mass_limit_g) {
            return Err(ReceiptReason::NoCapacity);
        }
        let mut left = quantity;
        let mut plan = Vec::new();
        for s in &self.stacks {
            if left == 0 {
                break;
            }
            if s.item == *item && s.quantity < spec.stack_limit {
                let add = (spec.stack_limit - s.quantity).min(left);
                plan.push(Change {
                    slot: s.slot,
                    item: item.clone(),
                    before: s.quantity,
                    after: s.quantity + add,
                    instance: None,
                });
                left -= add;
            }
        }
        for n in 1..=self.limits.slot_limit {
            if left == 0 {
                break;
            }
            let slot = ContainerSlot(n);
            if self.stack(slot).is_none() {
                let add = spec.stack_limit.min(left);
                plan.push(Change {
                    slot,
                    item: item.clone(),
                    before: 0,
                    after: add,
                    instance: None,
                });
                left -= add;
            }
        }
        if left > 0 {
            return Err(ReceiptReason::NoCapacity);
        }
        plan.sort_by_key(|c| c.slot);
        Ok(plan)
    }

    /// Plan placing the units of a unique item: each instance into its own
    /// empty slot, in ascending slot order. All fit within the slot and
    /// mass limits, or the plan is refused with `NO_CAPACITY`.
    pub fn place_instances(
        &self,
        item: &ItemId,
        spec: ItemSpec,
        instances: &[ItemInstanceId],
    ) -> Result<Vec<Change>, ReceiptReason> {
        if !spec.is_unique() || instances.is_empty() {
            return Err(ReceiptReason::NoCapacity);
        }
        let added = u64::try_from(instances.len())
            .ok()
            .and_then(|n| n.checked_mul(u64::from(spec.mass_g)))
            .and_then(|m| m.checked_add(self.mass_g))
            .ok_or(ReceiptReason::NoCapacity)?;
        if added > u64::from(self.limits.mass_limit_g) {
            return Err(ReceiptReason::NoCapacity);
        }
        let mut free = (1..=self.limits.slot_limit)
            .map(ContainerSlot)
            .filter(|slot| self.stack(*slot).is_none());
        let mut plan = Vec::with_capacity(instances.len());
        for instance in instances {
            let slot = free.next().ok_or(ReceiptReason::NoCapacity)?;
            plan.push(Change {
                slot,
                item: item.clone(),
                before: 0,
                after: 1,
                instance: Some(instance.clone()),
            });
        }
        Ok(plan)
    }

    /// Plan removing `quantity` units of `item` from stacks in ascending slot
    /// order. Refused with `OUT_OF_STOCK` on a shortage; nothing changes.
    pub fn remove(&self, item: &ItemId, quantity: u32) -> Result<Vec<Change>, ReceiptReason> {
        if quantity == 0 || self.units(item) < u64::from(quantity) {
            return Err(ReceiptReason::OutOfStock);
        }
        let mut left = quantity;
        let mut plan = Vec::new();
        for s in &self.stacks {
            if left == 0 {
                break;
            }
            if s.item == *item {
                let take = s.quantity.min(left);
                plan.push(Change {
                    slot: s.slot,
                    item: item.clone(),
                    before: s.quantity,
                    after: s.quantity - take,
                    instance: s.instance.clone(),
                });
                left -= take;
            }
        }
        Ok(plan)
    }

    /// The contents after `changes`, re-validated. `spec` is the moved
    /// item's spec, used for slots that were empty.
    pub fn after(&self, changes: &[Change], spec: ItemSpec) -> Result<Contents, Corrupt> {
        let mut stacks = self.stacks.clone();
        for c in changes {
            let at = stacks.iter().position(|s| s.slot == c.slot);
            match (at, c.after) {
                (Some(i), 0) => {
                    stacks.remove(i);
                }
                (Some(i), n) => stacks[i].quantity = n,
                (None, 0) => {}
                (None, n) => stacks.push(Stack {
                    slot: c.slot,
                    item: c.item.clone(),
                    quantity: n,
                    spec,
                    instance: c.instance.clone(),
                }),
            }
        }
        stacks.sort_by_key(|s| s.slot);
        Contents::new(self.limits, stacks)
    }
}

/// Validated `inventory.move` input: move `quantity` units of `item` from
/// one slot of the actor's bag to another, against `expected` version. A
/// unique stack is named by its slot and its instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveStack {
    from: ContainerSlot,
    to: ContainerSlot,
    item: ItemId,
    quantity: Quantity,
    expected: ContainerVersion,
    instance: Option<ItemInstanceId>,
}

impl MoveStack {
    /// Distinct slots are required before execution.
    pub fn new(
        from: ContainerSlot,
        to: ContainerSlot,
        item: ItemId,
        quantity: Quantity,
        expected: ContainerVersion,
    ) -> Result<MoveStack, InputError> {
        if from == to {
            return Err(InputError::SameSlot);
        }
        Ok(MoveStack {
            from,
            to,
            item,
            quantity,
            expected,
            instance: None,
        })
    }

    /// Name the unique stack's instance.
    pub fn with_instance(mut self, instance: Option<ItemInstanceId>) -> MoveStack {
        self.instance = instance;
        self
    }

    pub fn instance(&self) -> Option<&ItemInstanceId> {
        self.instance.as_ref()
    }

    pub fn from(&self) -> ContainerSlot {
        self.from
    }

    pub fn to(&self) -> ContainerSlot {
        self.to
    }

    pub fn item(&self) -> &ItemId {
        &self.item
    }

    pub fn quantity(&self) -> Quantity {
        self.quantity
    }

    pub fn expected(&self) -> ContainerVersion {
        self.expected
    }

    /// The canonical tuple compared for receipt equality: command, schema
    /// version, then `fromSlot, toSlot, itemId, quantity, expectedVersion`
    /// with the version in its decimal string form, and for a unique stack
    /// its `instanceId` last.
    pub fn intent(&self) -> String {
        let mut s = format!(
            "[\"inventory.move\",\"{MOVE_VERSION}\",{},{},\"{}\",{},\"{}\"",
            self.from.get(),
            self.to.get(),
            self.item.as_str(),
            self.quantity.get(),
            self.expected
        );
        if let Some(i) = &self.instance {
            s.push_str(&format!(",\"{}\"", i.as_str()));
        }
        s.push(']');
        s
    }

    /// Decide against the bag's current `version` and `contents`. The first
    /// applicable business refusal wins: a stale version is
    /// `STATE_CHANGED`; a slot beyond the bag is `LIMIT_EXCEEDED`; a source
    /// without the item is `STATE_CHANGED`; too few units is `OUT_OF_STOCK`;
    /// a destination holding another item is `SLOT_TAKEN` (no implicit swap);
    /// a destination without room is `NO_CAPACITY`. A source whose instance
    /// is not the one named (or a unique stack named without one) is
    /// `STATE_CHANGED`. On success returns both slot changes in ascending
    /// slot order.
    pub fn plan(
        &self,
        contents: &Contents,
        version: ContainerVersion,
    ) -> Result<Vec<Change>, ReceiptReason> {
        if version != self.expected {
            return Err(ReceiptReason::StateChanged);
        }
        let limits = contents.limits();
        if !limits.holds(self.from) || !limits.holds(self.to) {
            return Err(ReceiptReason::LimitExceeded);
        }
        let Some(source) = contents.stack(self.from).filter(|s| s.item == self.item) else {
            return Err(ReceiptReason::StateChanged);
        };
        if source.instance != self.instance {
            return Err(ReceiptReason::StateChanged);
        }
        let quantity = self.quantity.get();
        if source.quantity < quantity {
            return Err(ReceiptReason::OutOfStock);
        }
        let held = match contents.stack(self.to) {
            Some(d) if d.item != self.item => return Err(ReceiptReason::SlotTaken),
            Some(d) => d.quantity,
            None => 0,
        };
        let after = held
            .checked_add(quantity)
            .filter(|n| *n <= source.spec.stack_limit)
            .ok_or(ReceiptReason::NoCapacity)?;
        let mut plan = vec![
            Change {
                slot: self.from,
                item: self.item.clone(),
                before: source.quantity,
                after: source.quantity - quantity,
                instance: source.instance.clone(),
            },
            Change {
                slot: self.to,
                item: self.item.clone(),
                before: held,
                after,
                instance: source.instance.clone(),
            },
        ];
        plan.sort_by_key(|c| c.slot);
        Ok(plan)
    }
}

/// Validated operator issuance: `quantity` units of `item` into a
/// character's bag, for an explicit reason. The character, item and reason
/// form its stable grant key, so repeating it issues nothing more.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issue {
    pub item: ItemId,
    pub quantity: Quantity,
    pub note: Note,
}

impl Issue {
    /// The canonical tuple: command, schema version, item, quantity, reason.
    pub fn intent(&self) -> String {
        format!(
            "[\"inventory.issue\",\"{ISSUE_VERSION}\",\"{}\",{},{}]",
            self.item.as_str(),
            self.quantity.get(),
            json_string(self.note.as_str())
        )
    }
}

/// A JSON string literal. Validated text holds no control characters, so
/// only quotes and backslashes need escaping.
fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
