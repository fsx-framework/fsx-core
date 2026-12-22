// SPDX-License-Identifier: GPL-3.0-only
//! Wire parsing and the namespace filter of the world data store:
//! `data.getShared`, `data.listShared` and `data.setShared`, all
//! resource-level. Reads of another resource's namespace need it in
//! `[resources.<name>] data_read`; writes go to the caller's own.

use crate::calls::invalid;
use crate::config::Resource;
use crate::identity_ext::{canonical_json, exact_or_subset};
use fsx_core::executor::{Command, IdentityCommand};
use fsx_core::outcome::Refusal;
use fsx_domain::data::{DataKey, DataValue, DataVersion, KeyPrefix, MAX_SHARED_GET, Namespace};
use fsx_protocol::{Object, Value};
use fsx_types::{ErrorCode, OperationId, ResourceName};

fn namespace(input: &Object, caller: &ResourceName) -> Result<Namespace, Refusal> {
    match input.get("namespace") {
        None => Ok(caller.clone()),
        Some(Value::Str(s)) => Namespace::parse(s).map_err(|_| invalid("namespace is not valid")),
        _ => Err(invalid("namespace must be a string")),
    }
}

fn cursor(input: &Object) -> Result<Option<String>, Refusal> {
    match input.get("cursor") {
        None => Ok(None),
        Some(Value::Str(s)) if !s.is_empty() && s.len() <= 96 => Ok(Some(s.clone())),
        _ => Err(invalid("cursor must be a short string")),
    }
}

/// The executor command of a world data method.
pub fn command(
    method: &str,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    Ok(match method {
        "data.getShared" => {
            exact_or_subset(input, &["keys"], &["namespace", "cursor"])?;
            let Some(Value::Arr(items)) = input.get("keys") else {
                return Err(invalid("keys must be an array of 1 to 32 keys"));
            };
            if items.is_empty() || items.len() > MAX_SHARED_GET {
                return Err(invalid("keys must be an array of 1 to 32 keys"));
            }
            let keys = items
                .iter()
                .map(|item| match item {
                    Value::Str(s) => DataKey::parse(s).map_err(|_| invalid("invalid data key")),
                    _ => Err(invalid("keys entries must be strings")),
                })
                .collect::<Result<Vec<_>, _>>()?;
            IdentityCommand::SharedGet {
                namespace: namespace(input, &resource)?,
                keys,
                cursor: cursor(input)?,
            }
            .into()
        }
        "data.listShared" => {
            exact_or_subset(input, &[], &["namespace", "prefix", "cursor"])?;
            let prefix = match input.get("prefix") {
                None => KeyPrefix::default(),
                Some(Value::Str(s)) => KeyPrefix::parse(s)
                    .map_err(|_| invalid("prefix is 0 to 48 characters of a-z 0-9 . _ -"))?,
                _ => return Err(invalid("prefix must be a string")),
            };
            IdentityCommand::SharedList {
                namespace: namespace(input, &resource)?,
                prefix,
                cursor: cursor(input)?,
            }
            .into()
        }
        "data.setShared" => {
            exact_or_subset(input, &["key", "value", "expectedVersion"], &[])?;
            let key = match input.get("key") {
                Some(Value::Str(s)) => {
                    DataKey::parse(s).map_err(|_| invalid("invalid data key"))?
                }
                _ => return Err(invalid("key must be a string")),
            };
            let value = match input.get("value") {
                Some(Value::Null) => None,
                Some(v @ (Value::Obj(_) | Value::Arr(_))) => Some(
                    DataValue::from_canonical(&canonical_json(v))
                        .map_err(|_| invalid("value must be a JSON object or array up to 8 KiB"))?,
                ),
                _ => return Err(invalid("value must be a JSON object, array, or null")),
            };
            let expected = match input.get("expectedVersion") {
                Some(Value::Str(s)) => DataVersion::parse(s)
                    .map_err(|_| invalid("expectedVersion must be a canonical decimal string"))?,
                _ => return Err(invalid("expectedVersion must be a decimal string")),
            };
            IdentityCommand::SharedSet {
                resource,
                operation: operation.ok_or_else(|| invalid("operationId is required"))?,
                key,
                value,
                expected,
            }
            .into()
        }
        _ => return Err(Refusal::new(ErrorCode::Unsupported, "unknown method")),
    })
}

/// A read of another resource's world namespace needs it in `data_read`.
pub fn allowed(
    command: &Command,
    caller: &ResourceName,
    resource: Option<&Resource>,
) -> Result<(), Refusal> {
    let Command::Identity(c) = command else {
        return Ok(());
    };
    let namespace = match c.as_ref() {
        IdentityCommand::SharedGet { namespace, .. }
        | IdentityCommand::SharedList { namespace, .. } => namespace,
        _ => return Ok(()),
    };
    if namespace == caller || resource.is_some_and(|r| r.data_read.contains(namespace.as_str())) {
        Ok(())
    } else {
        Err(Refusal::new(
            ErrorCode::Forbidden,
            "resource may not read that data namespace",
        ))
    }
}
