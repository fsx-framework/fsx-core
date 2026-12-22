// SPDX-License-Identifier: GPL-3.0-only
//! Stashes, ground drops and giving.
//!
//! A container has exactly one kind: a character's bag, a merchant's stock,
//! a stash (one shared container, or one per character) or a ground drop.
//! The wire names a container only relative to the actor: its own bag, a
//! stash by ID (the shared one, or the actor's own per-character one) or a
//! drop by its opaque ID. No reference reaches another character's bag or
//! per-character stash.
//!
//! The plans here are whole-or-nothing over container snapshots read inside
//! the transaction, with the first applicable business refusal in a fixed
//! order, and checked arithmetic throughout. Reach (where the player stands)
//! is the calling resource's duty; the core enforces ownership, policy,
//! versions, limits and conservation.

use crate::inventory::{
    Change, ContainerLimits, ContainerSlot, ContainerVersion, Contents, ItemId, Label, MAX_KEY,
};
use crate::items::ItemInstanceId;
use crate::shop::Requirement;
use crate::vehicles::{VehicleId, VehiclePart};
use fsx_types::num::{MAX_DECIMAL, parse_decimal};
use fsx_types::{CharacterId, Quantity, ReceiptReason};
use std::fmt;

/// Command schema versions recorded in receipts.
pub const TRANSFER_VERSION: &str = "1.0";
pub const DROP_VERSION: &str = "1.0";
pub const GIVE_VERSION: &str = "1.0";
pub const CLOSE_VERSION: &str = "1.0";

/// A position component's bound: 20,000 m in centimetres.
pub const MAX_POSITION_CM: i32 = 2_000_000;
/// The largest routing bucket.
pub const MAX_BUCKET: u32 = 2_147_483_647;
/// `[inventory.drops]` defaults and bounds.
pub const DROP_SLOTS: u32 = 20;
pub const DROP_MASS_G: u32 = 100_000;
pub const DROP_LIFETIME_MINUTES: u32 = 30;
pub const MAX_LIFETIME_MINUTES: u32 = 10_080;
/// A stash's published reach radius, in centimetres: 0.5–50 m, 2 m default.
pub const MIN_RADIUS_CM: u32 = 50;
pub const MAX_RADIUS_CM: u32 = 5_000;
pub const DEFAULT_RADIUS_CM: u32 = 200;

/// Why a container input was refused before execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputError {
    Stash,
    Drop,
    Position,
    Bucket,
    /// Both sides are the actor's bag: that is `inventory.move`.
    BagToBag,
    /// Neither side is the bag and the two containers differ.
    Unrelated,
    SameSlot,
    Version,
    SelfGive,
    Lifetime,
    Radius,
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            InputError::Stash => "stash IDs follow the catalog key rule",
            InputError::Drop => "a drop ID is drop_ followed by 16 lowercase hex digits",
            InputError::Position => {
                "a position is x, y and z in metres, each within 20000, to the centimetre"
            }
            InputError::Bucket => "bucket must be an integer from 0 to 2147483647",
            InputError::BagToBag => "a move inside the bag is inventory.move",
            InputError::Unrelated => {
                "one side must be the actor's bag, unless both are the same stash or drop"
            }
            InputError::SameSlot => "fromSlot and toSlot must differ inside one container",
            InputError::Version => "a version is a canonical decimal string",
            InputError::SelfGive => "a character cannot give to itself",
            InputError::Lifetime => "lifetime_minutes must be from 0 to 10080",
            InputError::Radius => "radius must be from 0.5 to 50 metres",
        })
    }
}

impl std::error::Error for InputError {}

/// The catalog key rule.
fn catalog_key(text: &str) -> bool {
    let b = text.as_bytes();
    !b.is_empty()
        && b.len() <= MAX_KEY
        && b[0].is_ascii_lowercase()
        && b.iter().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
        })
}

/// A configured stash: `[stashes.<id>]`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StashId(String);

impl StashId {
    pub fn parse(text: &str) -> Result<StashId, InputError> {
        if catalog_key(text) {
            Ok(StashId(text.to_owned()))
        } else {
            Err(InputError::Stash)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for StashId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "StashId({})", self.0)
    }
}

impl fmt::Display for StashId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A ground drop: `drop_` and 16 lowercase hex digits, random and never
/// reused.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DropId(String);

impl DropId {
    pub fn parse(text: &str) -> Result<DropId, InputError> {
        let ok = text.len() == 21
            && text.starts_with("drop_")
            && text[5..]
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c));
        if ok {
            Ok(DropId(text.to_owned()))
        } else {
            Err(InputError::Drop)
        }
    }

    /// The ID for 64 random bits.
    pub fn from_bits(bits: u64) -> DropId {
        DropId(format!("drop_{bits:016x}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for DropId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DropId({})", self.0)
    }
}

impl fmt::Display for DropId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One coordinate in whole centimetres, within 20,000 m.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Centimetres(i32);

impl Centimetres {
    pub fn new(cm: i64) -> Result<Centimetres, InputError> {
        i32::try_from(cm)
            .ok()
            .filter(|c| (-MAX_POSITION_CM..=MAX_POSITION_CM).contains(c))
            .map(Centimetres)
            .ok_or(InputError::Position)
    }

    /// A finite number of metres within 20,000, rounded to the centimetre
    /// (half away from zero).
    pub fn from_metres(metres: f64) -> Result<Centimetres, InputError> {
        if !metres.is_finite() || metres.abs() > 20_000.0 {
            return Err(InputError::Position);
        }
        let cm = (metres * 100.0).round();
        // In range after the bound above; the cast cannot truncate.
        Centimetres::new(cm as i64)
    }

    /// The canonical wire form: decimal metres with at most two fraction
    /// digits, no trailing fraction zero, no leading zero, no `-0`.
    pub fn parse(text: &str) -> Result<Centimetres, InputError> {
        let (negative, body) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let (whole, fraction) = match body.split_once('.') {
            Some((w, f)) => (w, Some(f)),
            None => (body, None),
        };
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if !digits(whole) || (whole.len() > 1 && whole.starts_with('0')) || whole.len() > 5 {
            return Err(InputError::Position);
        }
        let mut cm = whole
            .parse::<i64>()
            .map_err(|_| InputError::Position)?
            .checked_mul(100)
            .ok_or(InputError::Position)?;
        if let Some(f) = fraction {
            if !digits(f) || f.len() > 2 || f.ends_with('0') {
                return Err(InputError::Position);
            }
            let n = f.parse::<i64>().map_err(|_| InputError::Position)?;
            cm += if f.len() == 1 { n * 10 } else { n };
        }
        if negative {
            if cm == 0 {
                return Err(InputError::Position);
            }
            cm = -cm;
        }
        Centimetres::new(cm)
    }

    pub const fn get(self) -> i32 {
        self.0
    }

    /// Metres as a number, for presentation.
    pub fn metres(self) -> f64 {
        f64::from(self.0) / 100.0
    }
}

impl fmt::Display for Centimetres {
    /// The canonical wire form [`Centimetres::parse`] accepts.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.0 < 0 { "-" } else { "" };
        let abs = self.0.unsigned_abs();
        let (whole, cents) = (abs / 100, abs % 100);
        match cents {
            0 => write!(f, "{sign}{whole}"),
            c if c % 10 == 0 => write!(f, "{sign}{whole}.{}", c / 10),
            c => write!(f, "{sign}{whole}.{c:02}"),
        }
    }
}

/// A ground position, in centimetres.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Position {
    pub x: Centimetres,
    pub y: Centimetres,
    pub z: Centimetres,
}

/// A routing bucket: 0 to 2,147,483,647.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Bucket(u32);

impl Bucket {
    pub fn new(n: u32) -> Result<Bucket, InputError> {
        if n <= MAX_BUCKET {
            Ok(Bucket(n))
        } else {
            Err(InputError::Bucket)
        }
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

/// A container as the wire names it, relative to the actor.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ContainerRef {
    /// The actor's own bag.
    Bag,
    /// A shared stash, or the actor's own per-character stash.
    Stash(StashId),
    Drop(DropId),
    /// A vehicle's trunk or glovebox, for its owner or a key holder.
    Vehicle(VehicleId, VehiclePart),
}

impl ContainerRef {
    pub fn kind(&self) -> &'static str {
        match self {
            ContainerRef::Bag => "bag",
            ContainerRef::Stash(_) => "stash",
            ContainerRef::Drop(_) => "drop",
            ContainerRef::Vehicle(..) => "vehicle",
        }
    }

    pub fn id(&self) -> Option<&str> {
        match self {
            ContainerRef::Bag => None,
            ContainerRef::Stash(s) => Some(s.as_str()),
            ContainerRef::Drop(d) => Some(d.as_str()),
            ContainerRef::Vehicle(v, _) => Some(v.as_str()),
        }
    }

    /// A vehicle container's part.
    pub fn part(&self) -> Option<VehiclePart> {
        match self {
            ContainerRef::Vehicle(_, p) => Some(*p),
            _ => None,
        }
    }

    /// The reference inside a canonical intent tuple: `["bag"]`,
    /// `["stash","<id>"]`, `["drop","drop_…"]` or
    /// `["vehicle","<id>","trunk"]`. IDs are tokens, keys or hex, so no
    /// escaping is needed.
    pub fn intent(&self) -> String {
        match (self.id(), self.part()) {
            (None, _) => format!("[\"{}\"]", self.kind()),
            (Some(id), None) => format!("[\"{}\",\"{id}\"]", self.kind()),
            (Some(id), Some(p)) => format!("[\"{}\",\"{id}\",\"{}\"]", self.kind(), p.as_str()),
        }
    }
}

/// Who a stash belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StashOwner {
    /// One container for the world.
    Shared,
    /// One container per character, created by its first item.
    Character,
}

impl StashOwner {
    pub fn parse(text: &str) -> Option<StashOwner> {
        match text {
            "shared" => Some(StashOwner::Shared),
            "character" => Some(StashOwner::Character),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            StashOwner::Shared => "shared",
            StashOwner::Character => "character",
        }
    }
}

/// A configured stash as the world keeps it. The published position and
/// radius are presentation only and stay in the configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StashDef {
    pub id: StashId,
    pub label: Label,
    pub limits: ContainerLimits,
    pub owner: StashOwner,
    /// Group, minimum grade and duty, with the meaning they have for offers.
    pub requirement: Option<Requirement>,
}

/// `[inventory.drops]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DropSettings {
    pub limits: ContainerLimits,
    /// Minutes after the last change; 0: never.
    pub lifetime_minutes: u32,
    pub clear_on_restart: bool,
}

impl DropSettings {
    pub fn new(
        limits: ContainerLimits,
        lifetime_minutes: u32,
        clear_on_restart: bool,
    ) -> Result<DropSettings, InputError> {
        if lifetime_minutes > MAX_LIFETIME_MINUTES {
            return Err(InputError::Lifetime);
        }
        Ok(DropSettings {
            limits,
            lifetime_minutes,
            clear_on_restart,
        })
    }

    /// When a drop changed at `changed_at` (Unix seconds) expires, or never.
    pub fn expires_at(&self, changed_at: i64) -> Option<i64> {
        (self.lifetime_minutes > 0)
            .then(|| changed_at.saturating_add(i64::from(self.lifetime_minutes) * 60))
    }
}

/// A container version as a caller saw it: `"0"` for a per-character stash
/// that does not exist yet, otherwise a positive version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SeenVersion(u64);

impl SeenVersion {
    pub const ABSENT: SeenVersion = SeenVersion(0);

    /// From the canonical decimal wire form, `"0"` included.
    pub fn parse(text: &str) -> Result<SeenVersion, InputError> {
        parse_decimal("version", text, MAX_DECIMAL)
            .map(SeenVersion)
            .map_err(|_| InputError::Version)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

impl From<ContainerVersion> for SeenVersion {
    fn from(v: ContainerVersion) -> SeenVersion {
        SeenVersion(v.get())
    }
}

impl fmt::Display for SeenVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// One side of a transfer as read inside the transaction. A per-character
/// stash that does not exist yet is empty at version 0.
#[derive(Clone, Debug)]
pub struct Side<'a> {
    pub contents: &'a Contents,
    pub version: SeenVersion,
    /// A drop that closed or expired.
    pub closed: bool,
}

/// Both sides' slot changes, each in ascending slot order. Inside one
/// container every change is in `from` and `to` is empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferPlan {
    pub from: Vec<Change>,
    pub to: Vec<Change>,
}

/// Validated `inventory.transfer` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferStack {
    from: ContainerRef,
    from_slot: ContainerSlot,
    to: ContainerRef,
    to_slot: ContainerSlot,
    item: ItemId,
    quantity: Quantity,
    from_version: SeenVersion,
    to_version: SeenVersion,
    instance: Option<ItemInstanceId>,
}

impl TransferStack {
    /// At least one side is the bag, unless both are the same stash or
    /// drop; inside one container the slots differ.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        from: ContainerRef,
        from_slot: ContainerSlot,
        to: ContainerRef,
        to_slot: ContainerSlot,
        item: ItemId,
        quantity: Quantity,
        from_version: SeenVersion,
        to_version: SeenVersion,
    ) -> Result<TransferStack, InputError> {
        match (&from, &to) {
            (ContainerRef::Bag, ContainerRef::Bag) => return Err(InputError::BagToBag),
            (ContainerRef::Bag, _) | (_, ContainerRef::Bag) => {}
            (a, b) if a == b => {
                if from_slot == to_slot {
                    return Err(InputError::SameSlot);
                }
            }
            _ => return Err(InputError::Unrelated),
        }
        Ok(TransferStack {
            from,
            from_slot,
            to,
            to_slot,
            item,
            quantity,
            from_version,
            to_version,
            instance: None,
        })
    }

    /// Name the unique stack's instance: the source must hold it.
    pub fn with_instance(mut self, instance: Option<ItemInstanceId>) -> TransferStack {
        self.instance = instance;
        self
    }

    pub fn instance(&self) -> Option<&ItemInstanceId> {
        self.instance.as_ref()
    }

    pub fn from(&self) -> &ContainerRef {
        &self.from
    }

    pub fn to(&self) -> &ContainerRef {
        &self.to
    }

    pub fn from_slot(&self) -> ContainerSlot {
        self.from_slot
    }

    pub fn to_slot(&self) -> ContainerSlot {
        self.to_slot
    }

    pub fn item(&self) -> &ItemId {
        &self.item
    }

    pub fn quantity(&self) -> Quantity {
        self.quantity
    }

    /// Both sides are one stash or drop.
    pub fn inside_one(&self) -> bool {
        self.from == self.to
    }

    /// The canonical tuple: command, schema version, then `from, fromSlot,
    /// to, toSlot, itemId, quantity, fromVersion, toVersion`, and
    /// `instanceId` last when given.
    pub fn intent(&self) -> String {
        let mut s = format!(
            "[\"inventory.transfer\",\"{TRANSFER_VERSION}\",{},{},{},{},\"{}\",{},\"{}\",\"{}\"",
            self.from.intent(),
            self.from_slot.get(),
            self.to.intent(),
            self.to_slot.get(),
            self.item.as_str(),
            self.quantity.get(),
            self.from_version,
            self.to_version
        );
        push_instance(&mut s, self.instance.as_ref());
        s
    }

    /// Decide against both sides. `allowed` is the stash policy verdict
    /// for the actor. The first applicable refusal wins: a policy denial is
    /// `POLICY_DENIED`; a closed or expired drop `CONTAINER_CLOSED`; a stale
    /// version on either side `STATE_CHANGED`; a slot beyond its container
    /// `LIMIT_EXCEEDED`; a source without the item `STATE_CHANGED`; too few
    /// units `OUT_OF_STOCK`; a destination holding another item
    /// `SLOT_TAKEN`; no room for the stack or, across containers, for the
    /// mass `NO_CAPACITY`. No implicit swap.
    pub fn plan(
        &self,
        from: &Side<'_>,
        to: &Side<'_>,
        allowed: bool,
    ) -> Result<TransferPlan, ReceiptReason> {
        if !allowed {
            return Err(ReceiptReason::PolicyDenied);
        }
        if from.closed || to.closed {
            return Err(ReceiptReason::ContainerClosed);
        }
        if from.version != self.from_version || to.version != self.to_version {
            return Err(ReceiptReason::StateChanged);
        }
        let holds = |side: &Side<'_>, slot: ContainerSlot| {
            slot.get() <= side.contents.limits().slot_limit()
        };
        if !holds(from, self.from_slot) || !holds(to, self.to_slot) {
            return Err(ReceiptReason::LimitExceeded);
        }
        let Some(source) = from
            .contents
            .stack(self.from_slot)
            .filter(|s| s.item == self.item)
            .filter(|s| named(s.instance.as_ref(), self.instance.as_ref()))
        else {
            return Err(ReceiptReason::StateChanged);
        };
        let quantity = self.quantity.get();
        if source.quantity < quantity {
            return Err(ReceiptReason::OutOfStock);
        }
        let held = match to.contents.stack(self.to_slot) {
            Some(d) if d.item != self.item => return Err(ReceiptReason::SlotTaken),
            Some(d) => d.quantity,
            None => 0,
        };
        let after = held
            .checked_add(quantity)
            .filter(|n| *n <= source.spec.stack_limit())
            .ok_or(ReceiptReason::NoCapacity)?;
        if !self.inside_one() {
            let mass = u64::from(quantity)
                .checked_mul(u64::from(source.spec.mass_g()))
                .and_then(|m| m.checked_add(to.contents.mass_g()))
                .ok_or(ReceiptReason::NoCapacity)?;
            if mass > u64::from(to.contents.limits().mass_limit_g()) {
                return Err(ReceiptReason::NoCapacity);
            }
        }
        let taken = Change {
            slot: self.from_slot,
            item: self.item.clone(),
            before: source.quantity,
            after: source.quantity - quantity,
            instance: source.instance.clone(),
        };
        let placed = Change {
            slot: self.to_slot,
            item: self.item.clone(),
            before: held,
            after,
            instance: source.instance.clone(),
        };
        Ok(if self.inside_one() {
            let mut both = vec![taken, placed];
            both.sort_by_key(|c| c.slot);
            TransferPlan {
                from: both,
                to: Vec::new(),
            }
        } else {
            TransferPlan {
                from: vec![taken],
                to: vec![placed],
            }
        })
    }
}

/// Validated `inventory.drop` input: a new drop at `position` in `bucket`
/// holding the moved units in its slot 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DropStack {
    pub from_slot: ContainerSlot,
    pub item: ItemId,
    pub quantity: Quantity,
    pub expected: ContainerVersion,
    pub position: Position,
    pub bucket: Bucket,
    /// For a unique stack: the instance the caller saw there.
    pub instance: Option<ItemInstanceId>,
}

impl DropStack {
    /// The canonical tuple: command, schema version, then `fromSlot,
    /// itemId, quantity, expectedVersion, position, bucket`, the position in
    /// whole centimetres, and `instanceId` last when given.
    pub fn intent(&self) -> String {
        let mut s = format!(
            "[\"inventory.drop\",\"{DROP_VERSION}\",{},\"{}\",{},\"{}\",[{},{},{}],{}",
            self.from_slot.get(),
            self.item.as_str(),
            self.quantity.get(),
            self.expected,
            self.position.x.get(),
            self.position.y.get(),
            self.position.z.get(),
            self.bucket.get()
        );
        push_instance(&mut s, self.instance.as_ref());
        s
    }

    /// Decide against the bag and the drop limits: `STATE_CHANGED` for a
    /// stale version, `LIMIT_EXCEEDED` for a slot beyond the bag,
    /// `STATE_CHANGED` for a source without the item, `OUT_OF_STOCK` for
    /// too few units and `NO_CAPACITY` when the units outweigh a drop.
    /// Returns the bag's change and the drop's slot 1.
    pub fn plan(
        &self,
        bag: &Contents,
        version: ContainerVersion,
        drop: ContainerLimits,
    ) -> Result<(Change, Change), ReceiptReason> {
        if version != self.expected {
            return Err(ReceiptReason::StateChanged);
        }
        if self.from_slot.get() > bag.limits().slot_limit() {
            return Err(ReceiptReason::LimitExceeded);
        }
        let Some(source) = bag
            .stack(self.from_slot)
            .filter(|s| s.item == self.item)
            .filter(|s| named(s.instance.as_ref(), self.instance.as_ref()))
        else {
            return Err(ReceiptReason::StateChanged);
        };
        let quantity = self.quantity.get();
        if source.quantity < quantity {
            return Err(ReceiptReason::OutOfStock);
        }
        let mass = u64::from(quantity)
            .checked_mul(u64::from(source.spec.mass_g()))
            .ok_or(ReceiptReason::NoCapacity)?;
        if mass > u64::from(drop.mass_limit_g()) || quantity > source.spec.stack_limit() {
            return Err(ReceiptReason::NoCapacity);
        }
        let first = ContainerSlot::new(1).map_err(|_| ReceiptReason::LimitExceeded)?;
        Ok((
            Change {
                slot: self.from_slot,
                item: self.item.clone(),
                before: source.quantity,
                after: source.quantity - quantity,
                instance: source.instance.clone(),
            },
            Change {
                slot: first,
                item: self.item.clone(),
                before: 0,
                after: quantity,
                instance: source.instance.clone(),
            },
        ))
    }
}

/// Validated `inventory.give` input: units from the actor's bag to another
/// character's bag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GiveStack {
    pub to: CharacterId,
    pub from_slot: ContainerSlot,
    pub item: ItemId,
    pub quantity: Quantity,
    pub expected: ContainerVersion,
    /// For a unique stack: the instance the caller saw there.
    pub instance: Option<ItemInstanceId>,
}

impl GiveStack {
    /// The canonical tuple: command, schema version, then `toCharacterId,
    /// fromSlot, itemId, quantity, expectedVersion`, and `instanceId` last
    /// when given. Character IDs are tokens, so no escaping is needed.
    pub fn intent(&self) -> String {
        let mut s = format!(
            "[\"inventory.give\",\"{GIVE_VERSION}\",\"{}\",{},\"{}\",{},\"{}\"",
            self.to.as_str(),
            self.from_slot.get(),
            self.item.as_str(),
            self.quantity.get(),
            self.expected
        );
        push_instance(&mut s, self.instance.as_ref());
        s
    }

    /// Giving to oneself is invalid input, never a business refusal.
    pub fn check_giver(&self, giver: &CharacterId) -> Result<(), InputError> {
        if *giver == self.to {
            Err(InputError::SelfGive)
        } else {
            Ok(())
        }
    }

    /// Decide against the giver's bag and the recipient's bag, `None` when
    /// the recipient is not a live selected character. In order:
    /// `RECIPIENT_UNAVAILABLE`, then the giver's `STATE_CHANGED`,
    /// `LIMIT_EXCEEDED`, `STATE_CHANGED` and `OUT_OF_STOCK`, then
    /// `NO_CAPACITY` when the whole quantity does not fit the recipient,
    /// filling compatible partial stacks in ascending slot order, then
    /// empty slots. Returns the giver's and the recipient's changes.
    pub fn plan(
        &self,
        giver: &Contents,
        version: ContainerVersion,
        recipient: Option<&Contents>,
    ) -> Result<(Change, Vec<Change>), ReceiptReason> {
        let recipient = recipient.ok_or(ReceiptReason::RecipientUnavailable)?;
        if version != self.expected {
            return Err(ReceiptReason::StateChanged);
        }
        if self.from_slot.get() > giver.limits().slot_limit() {
            return Err(ReceiptReason::LimitExceeded);
        }
        let Some(source) = giver
            .stack(self.from_slot)
            .filter(|s| s.item == self.item)
            .filter(|s| named(s.instance.as_ref(), self.instance.as_ref()))
        else {
            return Err(ReceiptReason::StateChanged);
        };
        let quantity = self.quantity.get();
        if source.quantity < quantity {
            return Err(ReceiptReason::OutOfStock);
        }
        let placed = match &source.instance {
            // A unique stack's one instance moves into the first free slot.
            Some(i) => {
                recipient.place_instances(&self.item, source.spec, std::slice::from_ref(i))?
            }
            None => recipient.place(&self.item, source.spec, quantity)?,
        };
        Ok((
            Change {
                slot: self.from_slot,
                item: self.item.clone(),
                before: source.quantity,
                after: source.quantity - quantity,
                instance: source.instance.clone(),
            },
            placed,
        ))
    }
}

/// Why a drop closed without being emptied by a transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CloseReason {
    /// `lifetime_minutes` after its last change.
    Expired,
    /// At startup, with `clear_on_restart`.
    Cleared,
}

impl CloseReason {
    /// The reason on each removal movement.
    pub const fn movement(self) -> &'static str {
        match self {
            CloseReason::Expired => "drop.expired",
            CloseReason::Cleared => "drop.cleared",
        }
    }

    /// The stored closing reason.
    pub const fn stored(self) -> &'static str {
        match self {
            CloseReason::Expired => "expired",
            CloseReason::Cleared => "cleared",
        }
    }
}

/// Closing a drop that still holds items: every stack leaves as a removal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseDrop {
    pub drop: DropId,
    pub reason: CloseReason,
}

impl CloseDrop {
    /// The canonical tuple: command, schema version, drop, reason.
    pub fn intent(&self) -> String {
        format!(
            "[\"inventory.drop.close\",\"{CLOSE_VERSION}\",\"{}\",\"{}\"]",
            self.drop.as_str(),
            self.reason.movement()
        )
    }

    /// Every stack emptied, in slot order.
    pub fn plan(contents: &Contents) -> Vec<Change> {
        contents
            .stacks()
            .iter()
            .map(|s| Change {
                slot: s.slot,
                item: s.item.clone(),
                before: s.quantity,
                after: 0,
                instance: s.instance.clone(),
            })
            .collect()
    }
}

/// Whether a source stack's instance is the one a caller named: always
/// when none was named.
fn named(held: Option<&ItemInstanceId>, wanted: Option<&ItemInstanceId>) -> bool {
    wanted.is_none() || held == wanted
}

/// Close a canonical tuple, with `instanceId` last when given.
fn push_instance(s: &mut String, instance: Option<&ItemInstanceId>) {
    if let Some(i) = instance {
        s.push_str(&format!(",\"{}\"", i.as_str()));
    }
    s.push(']');
}
