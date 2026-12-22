// SPDX-License-Identifier: GPL-3.0-only
//! Owned vehicles (module `vehicles`).
//!
//! A vehicle has a stable opaque ID, a model, a unique plate drawn from the
//! configured pattern, a unique 17-character VIN, an owner (a character),
//! up to 8 key holders, where it is stored (`garage:<id>`, `impound` or
//! `out`), bounded props and a version that advances once per change. The
//! inputs here form the canonical tuples compared for receipt equality and
//! decide each change against the stored vehicle, with the first applicable
//! business refusal in a fixed order.

use crate::groups::{Grade, GroupId};
use crate::inventory::{ContainerLimits, ContainerVersion};
use crate::items::canonical;
use fsx_types::num::{MAX_DECIMAL, parse_decimal};
use fsx_types::{CharacterId, ReceiptReason};
use serde_json::Value;
use std::fmt;

/// Command schema versions recorded in receipts.
pub const REGISTER_VERSION: &str = "1.0";
pub const STORE_VERSION: &str = "1.0";
pub const PROPS_VERSION: &str = "1.0";
pub const TRANSFER_VERSION: &str = "1.0";
pub const KEYS_VERSION: &str = "1.0";
/// Plates are exactly this long, as the plate pattern is.
pub const PLATE_LEN: usize = 8;
pub const VIN_LEN: usize = 17;
/// The longest model, class or garage key.
pub const MAX_KEY: usize = 32;
/// Most key holders per vehicle.
pub const MAX_KEYS: usize = 8;
/// The largest props object, in bytes of its canonical encoding.
pub const MAX_PROPS_BYTES: usize = 4096;
/// The longest props key.
pub const MAX_PROPS_KEY: usize = 64;
/// VIN characters: digits and capitals without I, O and Q.
pub const VIN_ALPHABET: &[u8] = b"0123456789ABCDEFGHJKLMNPRSTUVWXYZ";
/// The prefix of a minted vehicle ID.
pub const VEHICLE_PREFIX: &str = "veh_";

/// Why a vehicle input or setting was refused before execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputError {
    Vehicle,
    Model,
    Plate,
    Pattern,
    Vin,
    Garage,
    Stored,
    Class,
    Props,
    PropsSize,
    Keys,
    Version,
    Part,
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            InputError::Vehicle => "vehicleId must be 1-64 letters, digits, underscores or hyphens",
            InputError::Model => "model must be 1-32 characters of a-z 0-9 _",
            InputError::Plate => "a plate is 1-8 capital letters, digits or inner spaces",
            InputError::Pattern => {
                "plate_pattern is 8 characters: # a digit, A a letter, other capitals, digits or inner spaces literal, at least one # or A"
            }
            InputError::Vin => "a VIN is 17 digits and capitals other than I, O and Q",
            InputError::Garage => "a garage ID is 1-32 characters of a-z 0-9 _",
            InputError::Stored => "stored is garage:<id>, impound or out",
            InputError::Class => "a storage class is 1-32 characters of a-z 0-9 _",
            InputError::Props => {
                "props is an object of strings, non-negative integers, booleans, arrays and objects, keys 1-64 letters, digits or _"
            }
            InputError::PropsSize => "props must be at most 4096 bytes of JSON",
            InputError::Keys => "keys are at most 8 distinct character IDs",
            InputError::Version => "expectedVersion must be a positive canonical decimal string",
            InputError::Part => "a vehicle container part is trunk or glovebox",
        })
    }
}

impl std::error::Error for InputError {}

/// `a-z 0-9 _`, 1–32: models, storage classes and garages.
fn small_key(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_KEY
        && text
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

macro_rules! key_type {
    ($(#[$doc:meta])* $name:ident, $err:expr, $check:expr) => {
        $(#[$doc])*
        #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            pub fn parse(text: &str) -> Result<$name, InputError> {
                let check: fn(&str) -> bool = $check;
                if check(text) {
                    Ok($name(text.to_owned()))
                } else {
                    Err($err)
                }
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "({})"), self.0)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

key_type!(
    /// A vehicle's opaque ID: a token of 1–64 characters; minted ones are
    /// `veh_` and 32 hex digits.
    VehicleId,
    InputError::Vehicle,
    |t| fsx_types::check_token("vehicleId", t).is_ok()
);
key_type!(
    /// A vehicle model: 1–32 characters of `a-z 0-9 _`.
    Model,
    InputError::Model,
    small_key
);
key_type!(
    /// A storage class, `[vehicles.storage.<class>]`.
    VehicleClass,
    InputError::Class,
    small_key
);
key_type!(
    /// A garage, as in `garage:<id>`.
    GarageId,
    InputError::Garage,
    small_key
);
key_type!(
    /// A plate: 1–8 capitals, digits or inner spaces.
    Plate,
    InputError::Plate,
    |t| {
        !t.is_empty()
            && t.len() <= PLATE_LEN
            && !t.starts_with(' ')
            && !t.ends_with(' ')
            && t.bytes()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b' ')
    }
);
key_type!(
    /// A VIN: 17 characters of [`VIN_ALPHABET`].
    Vin,
    InputError::Vin,
    |t| t.len() == VIN_LEN && t.bytes().all(|c| VIN_ALPHABET.contains(&c))
);

impl VehicleId {
    /// The ID for 128 bits: `veh_` and 32 lowercase hex digits.
    pub fn from_bits(bits: u128) -> VehicleId {
        VehicleId(format!("{VEHICLE_PREFIX}{bits:032x}"))
    }
}

impl Vin {
    /// A VIN from 17 bytes of randomness, one character per byte.
    pub fn from_bytes(bytes: &[u8; VIN_LEN]) -> Vin {
        let n = VIN_ALPHABET.len();
        Vin(bytes
            .iter()
            .map(|b| char::from(VIN_ALPHABET[usize::from(*b) % n]))
            .collect())
    }
}

/// The class every configuration defines.
pub fn default_class() -> VehicleClass {
    VehicleClass("default".into())
}

/// `[vehicles] plate_pattern`: 8 characters, `#` a digit, `A` a capital,
/// any other capital, digit or inner space literal; at least one `#` or
/// `A`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PlatePattern(String);

impl PlatePattern {
    pub fn parse(text: &str) -> Result<PlatePattern, InputError> {
        let ok = text.len() == PLATE_LEN
            && !text.starts_with(' ')
            && !text.ends_with(' ')
            && text
                .bytes()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || matches!(c, b'#' | b' '))
            && text.bytes().any(|c| matches!(c, b'#' | b'A'));
        if ok {
            Ok(PlatePattern(text.to_owned()))
        } else {
            Err(InputError::Pattern)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// How many plates the pattern can make, saturating.
    pub fn space(&self) -> u64 {
        self.0.bytes().fold(1u64, |n, c| match c {
            b'#' => n.saturating_mul(10),
            b'A' => n.saturating_mul(26),
            _ => n,
        })
    }

    /// The plate with index `n` (mod the space) in mixed radix, the last
    /// placeholder varying fastest.
    pub fn nth(&self, n: u64) -> Plate {
        let mut n = n % self.space().max(1);
        let mut out: Vec<u8> = self.0.bytes().collect();
        for c in out.iter_mut().rev() {
            match *c {
                b'#' => {
                    *c = b'0' + (n % 10) as u8;
                    n /= 10;
                }
                b'A' => {
                    *c = b'A' + (n % 26) as u8;
                    n /= 26;
                }
                _ => {}
            }
        }
        Plate(String::from_utf8(out).unwrap_or_default())
    }
}

/// A container part of a vehicle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VehiclePart {
    Trunk,
    Glovebox,
}

impl VehiclePart {
    pub fn parse(text: &str) -> Result<VehiclePart, InputError> {
        match text {
            "trunk" => Ok(VehiclePart::Trunk),
            "glovebox" => Ok(VehiclePart::Glovebox),
            _ => Err(InputError::Part),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            VehiclePart::Trunk => "trunk",
            VehiclePart::Glovebox => "glovebox",
        }
    }
}

/// `[vehicles.storage.<class>]`: the limits of each part's container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageClass {
    pub trunk: ContainerLimits,
    pub glovebox: ContainerLimits,
}

impl StorageClass {
    pub fn limits(&self, part: VehiclePart) -> ContainerLimits {
        match part {
            VehiclePart::Trunk => self.trunk,
            VehiclePart::Glovebox => self.glovebox,
        }
    }
}

/// `[vehicles]`: the plate pattern, the storage classes (`default`
/// always among them) and the configured garages, the first of which is
/// where a new vehicle is stored by default. Without configured garages
/// any well-formed garage is accepted and the default is `garage:default`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VehicleSettings {
    pub plate: PlatePattern,
    pub classes: std::collections::BTreeMap<VehicleClass, StorageClass>,
    pub garages: Vec<GarageId>,
}

impl VehicleSettings {
    /// The limits of a class; a class no longer configured uses `default`.
    pub fn class(&self, class: &VehicleClass) -> Option<StorageClass> {
        self.classes
            .get(class)
            .or_else(|| self.classes.get(&default_class()))
            .copied()
    }

    /// `garage:<first configured garage>`, or `garage:default`.
    pub fn default_stored(&self) -> Stored {
        Stored::Garage(
            self.garages
                .first()
                .cloned()
                .unwrap_or_else(|| GarageId("default".into())),
        )
    }

    /// Impound, out, or a garage: any when none are configured, else a
    /// configured one.
    pub fn knows(&self, stored: &Stored) -> bool {
        stored
            .garage()
            .is_none_or(|g| self.garages.is_empty() || self.garages.contains(g))
    }
}

/// Where a vehicle is.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Stored {
    Garage(GarageId),
    Impound,
    Out,
}

impl Stored {
    pub fn parse(text: &str) -> Result<Stored, InputError> {
        match text {
            "impound" => Ok(Stored::Impound),
            "out" => Ok(Stored::Out),
            t => match t.strip_prefix("garage:") {
                Some(id) => GarageId::parse(id)
                    .map(Stored::Garage)
                    .map_err(|_| InputError::Stored),
                None => Err(InputError::Stored),
            },
        }
    }

    pub fn garage(&self) -> Option<&GarageId> {
        match self {
            Stored::Garage(g) => Some(g),
            _ => None,
        }
    }
}

impl fmt::Display for Stored {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Stored::Garage(g) => write!(f, "garage:{g}"),
            Stored::Impound => f.write_str("impound"),
            Stored::Out => f.write_str("out"),
        }
    }
}

fn props_key(k: &str) -> bool {
    !k.is_empty()
        && k.len() <= MAX_PROPS_KEY
        && k.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn props_value(v: &Value) -> bool {
    match v {
        Value::Array(items) => items.iter().all(props_value),
        Value::Object(map) => map.iter().all(|(k, v)| props_key(k) && props_value(v)),
        _ => true,
    }
}

/// A vehicle's props: a JSON object of at most 4 KiB canonical encoding.
/// Values are what the wire carries: strings, non-negative integers,
/// booleans, arrays and objects, no nulls; keys 1–64 ASCII letters,
/// digits or `_`. A resource encodes anything else, such as a fraction or
/// a negative mod index, as a string.
#[derive(Clone, PartialEq, Eq)]
pub struct Props {
    value: Value,
    text: String,
}

impl Props {
    pub fn empty() -> Props {
        Props {
            value: Value::Object(serde_json::Map::new()),
            text: "{}".into(),
        }
    }

    pub fn new(value: Value) -> Result<Props, InputError> {
        if !value.is_object() || !props_value(&value) {
            return Err(InputError::Props);
        }
        let text = canonical(&value).ok_or(InputError::Props)?;
        if text.len() > MAX_PROPS_BYTES {
            return Err(InputError::PropsSize);
        }
        Ok(Props { value, text })
    }

    pub fn parse(text: &str) -> Result<Props, InputError> {
        Props::new(serde_json::from_str(text).map_err(|_| InputError::Props)?)
    }

    pub fn value(&self) -> &Value {
        &self.value
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }
}

impl fmt::Debug for Props {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Props({} bytes)", self.text.len())
    }
}

/// Key holders: at most 8 distinct characters, kept sorted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Keys(Vec<CharacterId>);

impl Keys {
    pub fn new(mut keys: Vec<CharacterId>) -> Result<Keys, InputError> {
        keys.sort();
        let n = keys.len();
        keys.dedup();
        if keys.len() != n || keys.len() > MAX_KEYS {
            return Err(InputError::Keys);
        }
        Ok(Keys(keys))
    }

    pub fn holders(&self) -> &[CharacterId] {
        &self.0
    }

    pub fn holds(&self, c: &CharacterId) -> bool {
        self.0.binary_search(c).is_ok()
    }

    fn intent(&self) -> String {
        let ids: Vec<String> = self
            .0
            .iter()
            .map(|c| format!("\"{}\"", c.as_str()))
            .collect();
        format!("[{}]", ids.join(","))
    }
}

/// A vehicle version: positive, a decimal string on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VehicleVersion(u64);

impl VehicleVersion {
    pub const FIRST: VehicleVersion = VehicleVersion(1);

    pub fn new(n: u64) -> Result<VehicleVersion, InputError> {
        if (1..=MAX_DECIMAL).contains(&n) {
            Ok(VehicleVersion(n))
        } else {
            Err(InputError::Version)
        }
    }

    pub fn parse(text: &str) -> Result<VehicleVersion, InputError> {
        VehicleVersion::new(
            parse_decimal("version", text, MAX_DECIMAL).map_err(|_| InputError::Version)?,
        )
    }

    pub const fn get(self) -> u64 {
        self.0
    }

    pub fn next(self) -> Option<VehicleVersion> {
        VehicleVersion::new(self.0.checked_add(1)?).ok()
    }
}

impl fmt::Display for VehicleVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<VehicleVersion> for ContainerVersion {
    fn from(v: VehicleVersion) -> ContainerVersion {
        ContainerVersion::new(v.get()).unwrap_or(ContainerVersion::FIRST)
    }
}

/// Who owns a vehicle: a character, or a group whose members at `min_grade`
/// or above may use it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum VehicleOwner {
    Character(CharacterId),
    Group { group: GroupId, min_grade: Grade },
}

impl VehicleOwner {
    pub const fn kind(&self) -> &'static str {
        match self {
            VehicleOwner::Character(_) => "character",
            VehicleOwner::Group { .. } => "group",
        }
    }

    /// The owner's ID: a character ID or a group ID.
    pub fn id(&self) -> &str {
        match self {
            VehicleOwner::Character(c) => c.as_str(),
            VehicleOwner::Group { group, .. } => group.as_str(),
        }
    }

    pub fn character(&self) -> Option<&CharacterId> {
        match self {
            VehicleOwner::Character(c) => Some(c),
            VehicleOwner::Group { .. } => None,
        }
    }

    pub fn group(&self) -> Option<&GroupId> {
        match self {
            VehicleOwner::Character(_) => None,
            VehicleOwner::Group { group, .. } => Some(group),
        }
    }

    pub fn min_grade(&self) -> Option<Grade> {
        match self {
            VehicleOwner::Character(_) => None,
            VehicleOwner::Group { min_grade, .. } => Some(*min_grade),
        }
    }

    /// Extra canonical-tuple elements: none for a character, so intents
    /// from before group owners are unchanged; `,"group",<minGrade>` for a
    /// group.
    fn intent_tail(&self) -> String {
        match self {
            VehicleOwner::Character(_) => String::new(),
            VehicleOwner::Group { min_grade, .. } => format!(",\"group\",{}", min_grade.get()),
        }
    }
}

/// A stored, registered vehicle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vehicle {
    pub id: VehicleId,
    pub model: Model,
    pub plate: Plate,
    pub vin: Vin,
    pub owner: VehicleOwner,
    pub keys: Keys,
    pub stored: Stored,
    pub class: VehicleClass,
    pub props: Props,
    pub version: VehicleVersion,
}

impl Vehicle {
    /// Whether `c` may store it and open its containers: the character
    /// owner, a member of the owning group at its minimum grade (`grade`
    /// is `c`'s grade in that group), or a key holder.
    pub fn admits(&self, c: &CharacterId, grade: Option<Grade>) -> bool {
        self.keys.holds(c)
            || match &self.owner {
                VehicleOwner::Character(o) => o == c,
                VehicleOwner::Group { min_grade, .. } => grade.is_some_and(|g| g >= *min_grade),
            }
    }
}

/// A character in a canonical tuple: its ID or `null` for the actor.
fn character_intent(c: Option<&CharacterId>) -> String {
    c.map_or_else(|| "null".into(), |c| format!("\"{}\"", c.as_str()))
}

/// Validated `vehicle.register` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisterVehicle {
    /// The owner; the actor when absent and no group owns it.
    pub character: Option<CharacterId>,
    /// A group owner and its minimum grade, instead of a character.
    pub group: Option<(GroupId, Grade)>,
    pub model: Model,
    pub props: Option<Props>,
    pub class: Option<VehicleClass>,
    pub stored: Option<Stored>,
}

impl RegisterVehicle {
    /// The canonical tuple: command, schema version, then `characterId,
    /// model, props, class, stored`, each `null` when absent, and for a
    /// group owner `groupId, minGrade`.
    pub fn intent(&self) -> String {
        let text = |s: Option<String>| s.map_or_else(|| "null".into(), |s| format!("\"{s}\""));
        let group = self.group.as_ref().map_or_else(String::new, |(g, n)| {
            format!(",\"{}\",{}", g.as_str(), n.get())
        });
        format!(
            "[\"vehicle.register\",\"{REGISTER_VERSION}\",{},\"{}\",{},{},{}{group}]",
            character_intent(self.character.as_ref()),
            self.model.as_str(),
            self.props.as_ref().map_or("null", Props::as_str),
            text(self.class.as_ref().map(|c| c.as_str().to_owned())),
            text(self.stored.as_ref().map(Stored::to_string)),
        )
    }

    /// The owner: the group, the named character or the actor.
    pub fn owner(&self, actor: &CharacterId) -> VehicleOwner {
        match &self.group {
            Some((group, min_grade)) => VehicleOwner::Group {
                group: group.clone(),
                min_grade: *min_grade,
            },
            None => {
                VehicleOwner::Character(self.character.clone().unwrap_or_else(|| actor.clone()))
            }
        }
    }
}

/// The checks every change of an existing vehicle shares: a stale version
/// is `STATE_CHANGED`, then an actor without the right `POLICY_DENIED`.
pub(crate) fn decide(
    vehicle: &Vehicle,
    expected: VehicleVersion,
    allowed: bool,
) -> Result<VehicleVersion, ReceiptReason> {
    if vehicle.version != expected {
        return Err(ReceiptReason::StateChanged);
    }
    if !allowed {
        return Err(ReceiptReason::PolicyDenied);
    }
    // A version at the limit cannot change: the vehicle is full.
    vehicle.version.next().ok_or(ReceiptReason::LimitExceeded)
}

/// Validated `vehicle.setStored` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetStored {
    pub vehicle: VehicleId,
    pub stored: Stored,
    pub expected: VehicleVersion,
}

impl SetStored {
    pub fn intent(&self) -> String {
        format!(
            "[\"vehicle.setStored\",\"{STORE_VERSION}\",\"{}\",\"{}\",\"{}\"]",
            self.vehicle.as_str(),
            self.stored,
            self.expected
        )
    }

    /// Whoever the vehicle admits (`admitted`) may store it; `store_any`
    /// (impound) may store any vehicle. Returns the next version.
    pub fn plan(
        &self,
        vehicle: &Vehicle,
        admitted: bool,
        store_any: bool,
    ) -> Result<VehicleVersion, ReceiptReason> {
        decide(vehicle, self.expected, store_any || admitted)
    }
}

/// Validated `vehicle.setProps` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetProps {
    pub vehicle: VehicleId,
    pub props: Props,
    pub expected: VehicleVersion,
}

impl SetProps {
    pub fn intent(&self) -> String {
        format!(
            "[\"vehicle.setProps\",\"{PROPS_VERSION}\",\"{}\",{},\"{}\"]",
            self.vehicle.as_str(),
            self.props.as_str(),
            self.expected
        )
    }

    /// The `vehicle.update` grant is the authority: any vehicle. Returns the
    /// next version.
    pub fn plan(&self, vehicle: &Vehicle) -> Result<VehicleVersion, ReceiptReason> {
        decide(vehicle, self.expected, true)
    }
}

/// Validated `vehicle.transfer` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferVehicle {
    pub vehicle: VehicleId,
    /// A character, or a group with its minimum grade.
    pub to: VehicleOwner,
    pub expected: VehicleVersion,
}

impl TransferVehicle {
    /// `vehicleId, to, expectedVersion`, and for a group `"group",
    /// minGrade`: a transfer to a character keeps its earlier tuple.
    pub fn intent(&self) -> String {
        format!(
            "[\"vehicle.transfer\",\"{TRANSFER_VERSION}\",\"{}\",\"{}\",\"{}\"{}]",
            self.vehicle.as_str(),
            self.to.id(),
            self.expected,
            self.to.intent_tail()
        )
    }

    /// By the owner (`owns`: the character owner, or a manager of the
    /// owning group), to another owner that exists (`recipient_active`;
    /// `RECIPIENT_UNAVAILABLE` otherwise, after the version and owner
    /// checks). Returns the next version; the keys are cleared.
    pub fn plan(
        &self,
        vehicle: &Vehicle,
        owns: bool,
        recipient_active: bool,
    ) -> Result<VehicleVersion, ReceiptReason> {
        let next = decide(vehicle, self.expected, owns)?;
        if !recipient_active || self.to == vehicle.owner {
            return Err(ReceiptReason::RecipientUnavailable);
        }
        Ok(next)
    }
}

/// Validated `vehicle.setKeys` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetKeys {
    pub vehicle: VehicleId,
    pub keys: Keys,
    pub expected: VehicleVersion,
}

impl SetKeys {
    pub fn intent(&self) -> String {
        format!(
            "[\"vehicle.setKeys\",\"{KEYS_VERSION}\",\"{}\",{},\"{}\"]",
            self.vehicle.as_str(),
            self.keys.intent(),
            self.expected
        )
    }

    /// By the owner (`owns`, as for a transfer); every holder an active
    /// character (`RECIPIENT_UNAVAILABLE` otherwise). Returns the next
    /// version.
    pub fn plan(
        &self,
        vehicle: &Vehicle,
        owns: bool,
        holders_active: bool,
    ) -> Result<VehicleVersion, ReceiptReason> {
        let next = decide(vehicle, self.expected, owns)?;
        if !holders_active {
            return Err(ReceiptReason::RecipientUnavailable);
        }
        Ok(next)
    }
}
