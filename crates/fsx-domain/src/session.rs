// SPDX-License-Identifier: GPL-3.0-only
//! Session state: where a character was, its routing bucket, health and
//! armour, and whether it is dead or in last stand.
//!
//! `session.save` is last-write-wins and unreceipted, at most once per
//! 5 s per character. `session.setState` is durable. A position is three
//! coordinates in centimetres and a heading in hundredths of a degree from
//! 0 to 360, all canonical decimal strings of the position form on the wire.

use crate::containers::{Bucket, Centimetres, Position};
use std::fmt;

/// The least time between two accepted saves of one character.
pub const SAVE_INTERVAL_MS: i64 = 5_000;
/// The largest health or armour a save may record.
pub const MAX_HEALTH: u32 = 1_000;
pub const MAX_ARMOUR: u32 = 1_000;
/// A full turn in hundredths of a degree.
pub const FULL_TURN: u32 = 36_000;
/// Command schema version recorded in receipts.
pub const STATE_VERSION: &str = "1.0";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputError {
    Heading,
    Health,
    Armour,
    Empty,
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            InputError::Heading => "heading is degrees from 0 to 360 as a position string",
            InputError::Health => "health must be from 0 to 1000",
            InputError::Armour => "armour must be from 0 to 1000",
            InputError::Empty => "name at least one field to change",
        })
    }
}

impl std::error::Error for InputError {}

/// A heading in hundredths of a degree, 0 to 36,000.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Heading(u32);

impl Heading {
    pub fn new(centidegrees: u32) -> Result<Heading, InputError> {
        if centidegrees <= FULL_TURN {
            Ok(Heading(centidegrees))
        } else {
            Err(InputError::Heading)
        }
    }

    /// The canonical position string form: `"359.99"`, `"0"`, `"90.5"`.
    pub fn parse(text: &str) -> Result<Heading, InputError> {
        let cd = Centimetres::parse(text).map_err(|_| InputError::Heading)?;
        u32::try_from(cd.get())
            .map_err(|_| InputError::Heading)
            .and_then(Heading::new)
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

impl fmt::Display for Heading {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Within 0..=36,000, so a centimetre value of the same digits.
        match Centimetres::new(i64::from(self.0)) {
            Ok(c) => write!(f, "{c}"),
            Err(_) => write!(f, "0"),
        }
    }
}

/// Where a character stands and faces.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Placement {
    pub position: Position,
    pub heading: Heading,
}

/// A health or armour value.
pub fn health(n: u32) -> Result<u32, InputError> {
    if n <= MAX_HEALTH {
        Ok(n)
    } else {
        Err(InputError::Health)
    }
}

pub fn armour(n: u32) -> Result<u32, InputError> {
    if n <= MAX_ARMOUR {
        Ok(n)
    } else {
        Err(InputError::Armour)
    }
}

/// Validated `session.save` input: the fields to overwrite, at least one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SaveSession {
    pub placement: Option<Placement>,
    pub bucket: Option<Bucket>,
    pub health: Option<u32>,
    pub armour: Option<u32>,
}

impl SaveSession {
    pub fn new(
        placement: Option<Placement>,
        bucket: Option<Bucket>,
        health: Option<u32>,
        armour: Option<u32>,
    ) -> Result<SaveSession, InputError> {
        if placement.is_none() && bucket.is_none() && health.is_none() && armour.is_none() {
            return Err(InputError::Empty);
        }
        Ok(SaveSession {
            placement,
            bucket,
            health,
            armour,
        })
    }
}

/// How long a save must still wait after the last accepted one, in
/// milliseconds: `None` when it may be stored now. A clock that stepped
/// back behind the last save never blocks saving.
pub fn save_wait(last_saved_ms: Option<i64>, now_ms: i64) -> Option<u32> {
    let last = last_saved_ms?;
    let elapsed = now_ms.checked_sub(last)?;
    if !(0..SAVE_INTERVAL_MS).contains(&elapsed) {
        return None;
    }
    u32::try_from(SAVE_INTERVAL_MS - elapsed).ok()
}

/// Validated `session.setState` input: at least one flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetSessionState {
    pub dead: Option<bool>,
    pub last_stand: Option<bool>,
}

impl SetSessionState {
    pub fn new(
        dead: Option<bool>,
        last_stand: Option<bool>,
    ) -> Result<SetSessionState, InputError> {
        if dead.is_none() && last_stand.is_none() {
            return Err(InputError::Empty);
        }
        Ok(SetSessionState { dead, last_stand })
    }

    /// The canonical tuple: `dead, lastStand`, each a boolean or null.
    pub fn intent(&self) -> String {
        let flag = |b: Option<bool>| b.map_or("null".to_owned(), |b| b.to_string());
        format!(
            "[\"session.setState\",\"{STATE_VERSION}\",{},{}]",
            flag(self.dead),
            flag(self.last_stand)
        )
    }
}
