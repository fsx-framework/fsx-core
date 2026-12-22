// SPDX-License-Identifier: GPL-3.0-only
//! Typed field access on a strict JSON object.
//!
//! Every boundary value is read through [`FromWire`], so a frame field becomes
//! a checked `fsx-types` value or a refusal. Small values must be JSON
//! integers; sequences, revisions and amounts must be canonical decimal
//! strings; booleans must be true booleans. Optional fields are omitted, not
//! null, unless a schema says otherwise.

use crate::json::{Object, Value};
use fsx_types::{
    AccountId, Amount, Balance, CharacterId, ConnectionNonce, ContainerId, Epoch, EraId,
    FinalSource, Generation, InstanceId, LinkId, OperationId, Quantity, RequestId, ResourceName,
    Sequence, SessionId, TempSource, TypeError, ViewRev, WalletId, WorldId,
};
use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldError {
    Missing(&'static str),
    /// Present with the wrong JSON type, including null where a value is required.
    WrongType(&'static str),
    Invalid(&'static str, TypeError),
    /// A field this schema does not define. Carries the name, which the
    /// strict parser has already bounded.
    Unknown(String),
}

impl fmt::Display for FieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FieldError::Missing(name) => write!(f, "missing field {name}"),
            FieldError::WrongType(name) => write!(f, "field {name} has the wrong type"),
            FieldError::Invalid(name, e) => write!(f, "field {name}: {e}"),
            FieldError::Unknown(name) => write!(f, "unknown field {name:.64}"),
        }
    }
}

impl std::error::Error for FieldError {}

/// Why a wire value was refused, before the field name is attached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    WrongType,
    Invalid(TypeError),
}

pub trait FromWire: Sized {
    fn from_wire(value: &Value) -> Result<Self, Problem>;
}

impl FromWire for bool {
    fn from_wire(value: &Value) -> Result<Self, Problem> {
        match value {
            Value::Bool(b) => Ok(*b),
            _ => Err(Problem::WrongType),
        }
    }
}

impl FromWire for String {
    fn from_wire(value: &Value) -> Result<Self, Problem> {
        match value {
            Value::Str(s) => Ok(s.clone()),
            _ => Err(Problem::WrongType),
        }
    }
}

macro_rules! from_str_value {
    ($($t:ty),*) => {$(
        impl FromWire for $t {
            fn from_wire(value: &Value) -> Result<Self, Problem> {
                match value {
                    Value::Str(s) => <$t>::parse(s).map_err(Problem::Invalid),
                    _ => Err(Problem::WrongType),
                }
            }
        }
    )*};
}

from_str_value!(
    ConnectionNonce,
    ResourceName,
    AccountId,
    CharacterId,
    WalletId,
    ContainerId,
    SessionId,
    LinkId,
    Epoch,
    InstanceId,
    EraId,
    WorldId,
    OperationId,
    Sequence,
    ViewRev,
    RequestId,
    Amount,
    Balance
);

macro_rules! from_int_value {
    ($($t:ty),*) => {$(
        impl FromWire for $t {
            fn from_wire(value: &Value) -> Result<Self, Problem> {
                match value {
                    Value::Int(n) => <$t>::new(*n).map_err(Problem::Invalid),
                    _ => Err(Problem::WrongType),
                }
            }
        }
    )*};
}

from_int_value!(FinalSource, TempSource, Generation, Quantity);

fn attach<T>(name: &'static str, r: Result<T, Problem>) -> Result<T, FieldError> {
    r.map_err(|p| match p {
        Problem::WrongType => FieldError::WrongType(name),
        Problem::Invalid(e) => FieldError::Invalid(name, e),
    })
}

/// A required field.
pub fn field<T: FromWire>(obj: &Object, name: &'static str) -> Result<T, FieldError> {
    let value = obj.get(name).ok_or(FieldError::Missing(name))?;
    attach(name, T::from_wire(value))
}

/// An optional field: absent is `None`; null is refused.
pub fn optional<T: FromWire>(obj: &Object, name: &'static str) -> Result<Option<T>, FieldError> {
    match obj.get(name) {
        None => Ok(None),
        Some(value) => attach(name, T::from_wire(value)).map(Some),
    }
}

/// Refuse any field outside `allowed`.
pub fn only(obj: &Object, allowed: &[&str]) -> Result<(), FieldError> {
    match obj.keys().find(|k| !allowed.contains(k)) {
        Some(extra) => Err(FieldError::Unknown(extra.to_owned())),
        None => Ok(()),
    }
}
