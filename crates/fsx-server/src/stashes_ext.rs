// SPDX-License-Identifier: GPL-3.0-only
//! Runtime stashes at the server boundary: the exact input of `stash.define`
//! and `stash.remove`, each resource's `stash_limit`, and the guard that lets
//! a container call name a stash the configuration does not define.
//!
//! A configured stash keeps its rules (`[resources.<name>] stashes`). Any
//! other stash may be a runtime one: the call goes to the executor
//! guarded, and a runtime stash opens only for its defining resource or a
//! resource listing `@<definer>` in `stashes`; one that does not exist is
//! `INVALID_ARGUMENT` there, as before.

use crate::config::{Config, Resource};
use fsx_core::executor::{Command, ContainerCommand};
use fsx_core::outcome::Refusal;
use fsx_domain::containers::StashId;
use fsx_domain::groups::{Grade, GroupId};
use fsx_domain::inventory::{ContainerLimits, Label};
use fsx_domain::shop::Requirement;
use fsx_domain::stashes::{DEFAULT_STASH_LIMIT, DefineStash, RemoveStash, RuntimeOwner};
use fsx_protocol::{Object, Value};
use fsx_types::{CharacterId, ErrorCode, OperationId, ResourceName};

fn invalid(message: &'static str) -> Refusal {
    Refusal::new(ErrorCode::InvalidArgument, message)
}

fn fields(input: &Object, allowed: &[&str], required: &[&str]) -> Result<(), Refusal> {
    if input.keys().any(|k| !allowed.contains(&k)) {
        return Err(invalid("unknown input field"));
    }
    if required.iter().any(|f| input.get(f).is_none()) {
        return Err(invalid("a required input field is missing"));
    }
    Ok(())
}

fn text<'a>(input: &'a Object, key: &str) -> Option<&'a str> {
    match input.get(key) {
        Some(Value::Str(s)) => Some(s),
        _ => None,
    }
}

fn int(input: &Object, key: &str) -> Option<u32> {
    match input.get(key) {
        Some(Value::Int(n)) => Some(*n),
        _ => None,
    }
}

fn stash(input: &Object) -> Result<StashId, Refusal> {
    text(input, "stashId")
        .and_then(|s| StashId::parse(s).ok())
        .ok_or_else(|| {
            invalid("stashId is 1-48 characters of a-z 0-9 . _ -, starting with a letter")
        })
}

/// `owner`: absent or null for none, `{ characterId }`, or `{ groupId,
/// minGrade?, onDuty? }`.
fn owner(input: &Object) -> Result<RuntimeOwner, Refusal> {
    let bad = || invalid("owner is { characterId } or { groupId, minGrade?, onDuty? }");
    let o = match input.get("owner") {
        None | Some(Value::Null) => return Ok(RuntimeOwner::None),
        Some(Value::Obj(o)) => o,
        Some(_) => return Err(bad()),
    };
    if o.get("characterId").is_some() {
        fields(o, &["characterId"], &["characterId"]).map_err(|_| bad())?;
        return text(o, "characterId")
            .and_then(|c| CharacterId::parse(c).ok())
            .map(RuntimeOwner::Character)
            .ok_or_else(bad);
    }
    fields(o, &["groupId", "minGrade", "onDuty"], &["groupId"]).map_err(|_| bad())?;
    let group = text(o, "groupId")
        .and_then(|g| GroupId::parse(g).ok())
        .ok_or_else(bad)?;
    let min_grade = match o.get("minGrade") {
        None => Grade::new(0),
        Some(Value::Int(n)) => Grade::new(*n),
        Some(_) => return Err(bad()),
    }
    .map_err(|_| bad())?;
    let on_duty = match o.get("onDuty") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(bad()),
    };
    Ok(RuntimeOwner::Group(Requirement {
        group,
        min_grade,
        on_duty,
    }))
}

/// The executor command of `stash.define` or `stash.remove`. The define's
/// limit is filled by [`guard`].
pub(crate) fn resource_command(
    method: &str,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    let operation = operation.ok_or_else(|| invalid("operationId is required"))?;
    Ok(match method {
        "stash.define" => {
            fields(
                input,
                &["stashId", "label", "slotLimit", "massLimitG", "owner"],
                &["stashId", "label", "slotLimit", "massLimitG"],
            )?;
            let label = text(input, "label")
                .and_then(|l| Label::parse(l).ok())
                .ok_or_else(|| invalid("label is 1-48 characters without control characters"))?;
            let limits = int(input, "slotLimit")
                .zip(int(input, "massLimitG"))
                .and_then(|(s, m)| ContainerLimits::new(s, m).ok())
                .ok_or_else(|| invalid("slotLimit is 1 to 64 and massLimitG 1 to 1000000"))?;
            ContainerCommand::DefineStash {
                resource,
                operation,
                input: DefineStash {
                    stash: stash(input)?,
                    label,
                    limits,
                    owner: owner(input)?,
                },
                limit: DEFAULT_STASH_LIMIT,
            }
        }
        "stash.remove" => {
            fields(input, &["stashId"], &["stashId"])?;
            ContainerCommand::RemoveStash {
                resource,
                operation,
                input: RemoveStash {
                    stash: stash(input)?,
                },
            }
        }
        _ => return Err(Refusal::new(ErrorCode::Unsupported, "unknown method")),
    }
    .into())
}

/// Fill a definition's limit from the resource's `stash_limit`, and guard
/// a container call that names a stash the configuration does not define.
/// Other commands pass unchanged.
pub(crate) fn guard(
    command: Command,
    name: &ResourceName,
    resource: Option<&Resource>,
    cfg: &Config,
) -> Result<Command, Refusal> {
    let Command::Containers(c) = command else {
        return Ok(command);
    };
    if let ContainerCommand::DefineStash {
        resource: r,
        operation,
        input,
        ..
    } = *c
    {
        return Ok(ContainerCommand::DefineStash {
            resource: r,
            operation,
            input,
            limit: resource.map_or(DEFAULT_STASH_LIMIT, |r| r.stash_limit),
        }
        .into());
    }
    let configured = |s: &StashId| {
        cfg.inventory
            .as_ref()
            .is_some_and(|i| i.stashes.contains_key(s.as_str()))
    };
    if c.stashes().iter().all(|s| configured(s)) {
        return Ok(Command::Containers(c));
    }
    let mut access = vec![name.as_str().to_owned()];
    if let Some(r) = resource {
        access.extend(
            r.stashes
                .iter()
                .filter_map(|s| s.strip_prefix('@').map(str::to_owned)),
        );
    }
    Ok(ContainerCommand::Guarded { access, command: c }.into())
}
