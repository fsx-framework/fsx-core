// SPDX-License-Identifier: GPL-3.0-only
//! Character profiles and public numbers.
//!
//! A profile is a first and last name, a birth date, a gender and an
//! optional nationality and height. Names are 1–32 characters of letters,
//! spaces, `'` and `-`, trimmed and holding a letter; the birth date is a
//! calendar date whose age today lies within the configured bounds.
//!
//! A public number is a unique value per character and kind, drawn from a
//! pattern where `#` is a digit, `A` an uppercase letter and anything else
//! literal. [`NumberPattern`] treats its variable positions as one mixed
//! radix number, so a random index renders one value and the next index
//! the next value: the storage walks from a random start until a value is
//! free. Patterns are 8–16 printable ASCII characters with at least four
//! variable positions, at most six kinds.
//!
//! [`SetProfile`], [`DeleteCharacter`] and [`create_intent`] form the
//! canonical tuples compared for receipt equality.

use crate::identity::{CREATE_VERSION, CreateCharacter, DisplayName};
use fsx_types::CharacterId;
use std::fmt;

/// Characters in a first or last name.
pub const MAX_NAME_PART: usize = 32;
pub const MIN_HEIGHT_CM: u32 = 120;
pub const MAX_HEIGHT_CM: u32 = 220;
/// Default age bounds (`[identity.profile] min_age`, `max_age`).
pub const DEFAULT_MIN_AGE: u32 = 18;
pub const DEFAULT_MAX_AGE: u32 = 100;
/// The widest age bound a configuration may set.
pub const MAX_AGE_LIMIT: u32 = 150;
/// At most this many `[identity.numbers.<kind>]`.
pub const MAX_NUMBER_KINDS: usize = 6;
pub const MIN_NUMBER_LEN: usize = 8;
pub const MAX_NUMBER_LEN: usize = 16;
/// A pattern's least number of `#` and `A` positions: at least 10,000
/// values, so creation never runs out in a small world.
pub const MIN_NUMBER_VARIABLES: usize = 4;
/// Characters in a number kind.
pub const MAX_KIND: usize = 32;
/// Command schema versions recorded in receipts. A creation with a profile
/// is schema 1.1 of `character.create`; one without stays 1.0.
pub const CREATE_PROFILE_VERSION: &str = "1.1";
pub const SET_PROFILE_VERSION: &str = "1.0";
pub const DELETE_VERSION: &str = "1.0";

/// Why a profile or number input was refused before execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputError {
    Name,
    BirthDate,
    Age,
    AgeRule,
    Gender,
    Nationality,
    Height,
    DisplayName,
    Kind,
    Pattern,
    Number,
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            InputError::Name => {
                "a name is 1-32 characters of letters, spaces, ' and -, trimmed, with a letter"
            }
            InputError::BirthDate => "birthDate must be a calendar date as YYYY-MM-DD",
            InputError::Age => "the age on birthDate is outside the configured bounds",
            InputError::AgeRule => "min_age must be at most max_age, both 0 to 150",
            InputError::Gender => "gender must be male, female or nonbinary",
            InputError::Nationality => {
                "nationality must be 1-48 characters, trimmed, no control characters"
            }
            InputError::Height => "heightCm must be from 120 to 220",
            InputError::DisplayName => {
                "First Last exceeds a display name's 48 characters; give displayName"
            }
            InputError::Kind => "a number kind is 1-32 of a-z 0-9 _, starting with a letter",
            InputError::Pattern => {
                "a pattern is 8-16 printable ASCII characters with at least 4 of # and A"
            }
            InputError::Number => "a public number is 8-16 printable ASCII characters",
        })
    }
}

impl std::error::Error for InputError {}

/// A JSON string literal for text that holds no control characters.
pub(crate) fn json_string(text: &str) -> String {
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

/// A first or last name: 1–32 letters, spaces, `'` and `-`, trimmed, with
/// at least one letter.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct NamePart(String);

impl NamePart {
    pub fn parse(text: &str) -> Result<NamePart, InputError> {
        let count = text.chars().count();
        let ok = (1..=MAX_NAME_PART).contains(&count)
            && text.trim() == text
            && text.chars().any(char::is_alphabetic)
            && text
                .chars()
                .all(|c| c.is_alphabetic() || matches!(c, ' ' | '\'' | '-'));
        if ok {
            Ok(NamePart(text.to_owned()))
        } else {
            Err(InputError::Name)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A calendar date in the proleptic Gregorian calendar, years 1–9999.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date {
    year: u32,
    month: u32,
    day: u32,
}

fn leap(year: u32) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

fn days_in(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap(year) => 29,
        2 => 28,
        _ => 0,
    }
}

impl Date {
    pub fn new(year: u32, month: u32, day: u32) -> Result<Date, InputError> {
        if !(1..=9999).contains(&year) || day == 0 || day > days_in(year, month) {
            return Err(InputError::BirthDate);
        }
        Ok(Date { year, month, day })
    }

    /// `YYYY-MM-DD`, exactly ten characters.
    pub fn parse(text: &str) -> Result<Date, InputError> {
        let b = text.as_bytes();
        let shape = b.len() == 10
            && b[4] == b'-'
            && b[7] == b'-'
            && b.iter()
                .enumerate()
                .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit());
        if !shape {
            return Err(InputError::BirthDate);
        }
        let n = |s: &str| s.parse::<u32>().map_err(|_| InputError::BirthDate);
        Date::new(n(&text[..4])?, n(&text[5..7])?, n(&text[8..])?)
    }

    /// The UTC date of a Unix millisecond (days-to-civil, H. Hinnant).
    pub fn from_unix_ms(ms: i64) -> Date {
        let days = ms.div_euclid(86_400_000);
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        let clamp = |v: i64, lo: u32, hi: u32| u32::try_from(v).unwrap_or(lo).clamp(lo, hi);
        Date {
            year: clamp(year, 1, 9999),
            month: clamp(month, 1, 12),
            day: clamp(day, 1, 31),
        }
    }

    /// Whole years from `self` to `today`, or `None` before `self`. A
    /// 29 February birthday counts on 1 March in a common year.
    pub fn age_on(self, today: Date) -> Option<u32> {
        if today < self {
            return None;
        }
        let had_birthday = (today.month, today.day) >= (self.month, self.day);
        Some(today.year - self.year - u32::from(!had_birthday))
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Gender {
    Male,
    Female,
    Nonbinary,
}

impl Gender {
    pub fn parse(text: &str) -> Result<Gender, InputError> {
        match text {
            "male" => Ok(Gender::Male),
            "female" => Ok(Gender::Female),
            "nonbinary" => Ok(Gender::Nonbinary),
            _ => Err(InputError::Gender),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Gender::Male => "male",
            Gender::Female => "female",
            Gender::Nonbinary => "nonbinary",
        }
    }
}

/// A nationality: the display name rule with 48 characters.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Nationality(String);

impl Nationality {
    pub fn parse(text: &str) -> Result<Nationality, InputError> {
        // A display name is exactly 1–48 trimmed characters without
        // control characters, at most 192 bytes.
        DisplayName::parse(text)
            .map(|_| Nationality(text.to_owned()))
            .map_err(|_| InputError::Nationality)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A height of 120–220 cm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Height(u32);

impl Height {
    pub fn new(cm: u32) -> Result<Height, InputError> {
        if (MIN_HEIGHT_CM..=MAX_HEIGHT_CM).contains(&cm) {
            Ok(Height(cm))
        } else {
            Err(InputError::Height)
        }
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

/// A validated profile. The age rule is checked separately against the
/// configuration and today's date ([`AgeRule::check`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Profile {
    pub first: NamePart,
    pub last: NamePart,
    pub birth: Date,
    pub gender: Gender,
    pub nationality: Option<Nationality>,
    pub height: Option<Height>,
}

impl Profile {
    /// `First Last` as a display name, when it fits one.
    pub fn display_name(&self) -> Result<DisplayName, InputError> {
        DisplayName::parse(&format!("{} {}", self.first.as_str(), self.last.as_str()))
            .map_err(|_| InputError::DisplayName)
    }

    /// The canonical tuple of the profile inside a receipt intent:
    /// `[first, last, birthDate, gender, nationality|null, heightCm|null]`.
    pub fn tuple(&self) -> String {
        let nationality = self
            .nationality
            .as_ref()
            .map_or("null".to_owned(), |n| json_string(n.as_str()));
        let height = self
            .height
            .map_or("null".to_owned(), |h| h.get().to_string());
        format!(
            "[{},{},\"{}\",\"{}\",{nationality},{height}]",
            json_string(self.first.as_str()),
            json_string(self.last.as_str()),
            self.birth,
            self.gender.as_str()
        )
    }
}

/// `[identity.profile] min_age` and `max_age`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgeRule {
    min: u32,
    max: u32,
}

impl Default for AgeRule {
    fn default() -> AgeRule {
        AgeRule {
            min: DEFAULT_MIN_AGE,
            max: DEFAULT_MAX_AGE,
        }
    }
}

impl AgeRule {
    pub fn new(min: u32, max: u32) -> Result<AgeRule, InputError> {
        if min > max || max > MAX_AGE_LIMIT {
            return Err(InputError::AgeRule);
        }
        Ok(AgeRule { min, max })
    }

    pub const fn min(self) -> u32 {
        self.min
    }

    pub const fn max(self) -> u32 {
        self.max
    }

    /// The age on `today` of someone born on `birth` is within the bounds.
    pub fn check(self, birth: Date, today: Date) -> Result<(), InputError> {
        match birth.age_on(today) {
            Some(age) if (self.min..=self.max).contains(&age) => Ok(()),
            _ => Err(InputError::Age),
        }
    }
}

/// A public number kind such as `phone`: 1–32 of `a-z 0-9 _`, starting
/// with a letter.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NumberKind(String);

impl NumberKind {
    pub fn parse(text: &str) -> Result<NumberKind, InputError> {
        let b = text.as_bytes();
        let ok = (1..=MAX_KIND).contains(&b.len())
            && b[0].is_ascii_lowercase()
            && b.iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_');
        if ok {
            Ok(NumberKind(text.to_owned()))
        } else {
            Err(InputError::Kind)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for NumberKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn printable(text: &str) -> bool {
    (MIN_NUMBER_LEN..=MAX_NUMBER_LEN).contains(&text.len())
        && text.bytes().all(|b| b.is_ascii_graphic())
}

/// A stored or looked-up public number: 8–16 printable ASCII characters.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PublicNumber(String);

impl PublicNumber {
    pub fn parse(text: &str) -> Result<PublicNumber, InputError> {
        if printable(text) {
            Ok(PublicNumber(text.to_owned()))
        } else {
            Err(InputError::Number)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One position of a pattern.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Position {
    Digit,
    Letter,
    Literal(u8),
}

impl Position {
    const fn radix(self) -> u128 {
        match self {
            Position::Digit => 10,
            Position::Letter => 26,
            Position::Literal(_) => 1,
        }
    }
}

/// `[identity.numbers.<kind>] pattern`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NumberPattern {
    text: String,
    positions: Vec<Position>,
}

impl NumberPattern {
    pub fn parse(text: &str) -> Result<NumberPattern, InputError> {
        if !printable(text) {
            return Err(InputError::Pattern);
        }
        let positions: Vec<Position> = text
            .bytes()
            .map(|b| match b {
                b'#' => Position::Digit,
                b'A' => Position::Letter,
                other => Position::Literal(other),
            })
            .collect();
        let variables = positions
            .iter()
            .filter(|p| !matches!(p, Position::Literal(_)))
            .count();
        if variables < MIN_NUMBER_VARIABLES {
            return Err(InputError::Pattern);
        }
        Ok(NumberPattern {
            text: text.to_owned(),
            positions,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// How many values the pattern holds: at most 26^16, inside u128.
    pub fn space(&self) -> u128 {
        self.positions
            .iter()
            .fold(1u128, |acc, p| acc.saturating_mul(p.radix()))
    }

    /// The value at `index` (modulo the space): the last variable position
    /// is the least significant.
    pub fn render(&self, index: u128) -> PublicNumber {
        let mut rest = index % self.space();
        let mut out = vec![0u8; self.positions.len()];
        for (slot, p) in out.iter_mut().zip(&self.positions).rev() {
            *slot = match *p {
                Position::Literal(b) => b,
                Position::Digit => {
                    let d = (rest % 10) as u8;
                    rest /= 10;
                    b'0' + d
                }
                Position::Letter => {
                    let d = (rest % 26) as u8;
                    rest /= 26;
                    b'A' + d
                }
            };
        }
        // Every byte is printable ASCII: a digit, an uppercase letter or a
        // literal of the validated pattern.
        PublicNumber(String::from_utf8(out).unwrap_or_default())
    }

    /// Whether `value` has this pattern's shape.
    pub fn matches(&self, value: &str) -> bool {
        value.len() == self.positions.len()
            && value.bytes().zip(&self.positions).all(|(b, p)| match p {
                Position::Digit => b.is_ascii_digit(),
                Position::Letter => b.is_ascii_uppercase(),
                Position::Literal(l) => b == *l,
            })
    }
}

/// The canonical tuple of a `character.create` with a profile: schema 1.1,
/// the 1.0 fields, then the profile tuple. The display name is the one
/// stored: given, or `First Last`.
pub fn create_intent(input: &CreateCharacter, profile: &Profile) -> String {
    let base = input.intent();
    // `["character.create","1.0",slot,"name"]` gains the profile.
    let body = base
        .strip_prefix(&format!("[\"character.create\",\"{CREATE_VERSION}\","))
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or_default();
    format!(
        "[\"character.create\",\"{CREATE_PROFILE_VERSION}\",{body},{}]",
        profile.tuple()
    )
}

/// Validated `character.setProfile` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetProfile {
    pub character: CharacterId,
    pub profile: Profile,
}

impl SetProfile {
    pub fn intent(&self) -> String {
        format!(
            "[\"character.setProfile\",\"{SET_PROFILE_VERSION}\",\"{}\",{}]",
            self.character.as_str(),
            self.profile.tuple()
        )
    }
}

/// Validated `character.delete` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteCharacter {
    pub character: CharacterId,
}

impl DeleteCharacter {
    pub fn intent(&self) -> String {
        format!(
            "[\"character.delete\",\"{DELETE_VERSION}\",\"{}\"]",
            self.character.as_str()
        )
    }
}

/// `character.lookup`: by public number or by character ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lookup {
    Number {
        kind: NumberKind,
        value: PublicNumber,
    },
    Character(CharacterId),
}

/// The stock movement reason and ledger reason of a starter grant.
pub const STARTER: &str = "starter";

/// Place `[identity.starter] items` into a new, empty bag with `limits`, in
/// the given order: each item fills slots as an issuance does. `mint` names
/// the units of a unique item. Returns each item's slot changes, or
/// `NO_CAPACITY` when they do not all fit.
pub fn plan_starter(
    limits: crate::inventory::ContainerLimits,
    items: &[(crate::inventory::ItemId, crate::inventory::ItemSpec, u32)],
    mut mint: impl FnMut(&crate::inventory::ItemId, u32) -> Vec<crate::items::ItemInstanceId>,
) -> Result<Vec<Vec<crate::inventory::Change>>, fsx_types::ReceiptReason> {
    use crate::inventory::Contents;
    use fsx_types::ReceiptReason;
    let mut contents = Contents::new(limits, Vec::new()).map_err(|_| ReceiptReason::NoCapacity)?;
    let mut plans = Vec::with_capacity(items.len());
    for (item, spec, quantity) in items {
        let changes = if !spec.is_unique() {
            contents.place(item, *spec, *quantity)?
        } else if *quantity <= limits.slot_limit() {
            contents.place_instances(item, *spec, &mint(item, *quantity))?
        } else {
            // One slot each: more than the bag has are not minted at all.
            return Err(ReceiptReason::NoCapacity);
        };
        contents = contents
            .after(&changes, *spec)
            .map_err(|_| ReceiptReason::NoCapacity)?;
        plans.push(changes);
    }
    Ok(plans)
}
