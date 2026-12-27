// SPDX-License-Identifier: GPL-3.0-only
//! The `call` method table: the capability each
//! method needs, its exact input schema, and the wire `value` of each
//! executor response. Inputs are validated whole before any work is queued:
//! unknown, missing or ill-typed fields are `INVALID_ARGUMENT`.

use crate::config::Resource;
use crate::methods::{FIELDS, METHODS, READ_FRESH, RESOURCE_METHODS};
use fsx_core::executor::{At, Command, Response};
use fsx_core::outcome::Refusal;
use fsx_core::roster::GroupView;
use fsx_domain::groups::{AssignGroup, Expected, Grade, GroupId, RemoveGroup, SetPrimary};
use fsx_protocol::{Object, Value};
use fsx_types::{CharacterId, ErrorCode, OperationId, ResourceName, ViewRev};
use serde_json::json;

/// Which capability a method needs, and whether it carries an operation ID
/// (the catalog in `methods.rs`).
pub fn method_rule(method: &str) -> Option<(&'static str, bool)> {
    METHODS
        .iter()
        .find(|m| m.name == method)
        .map(|m| (m.capability, m.operation))
}

/// [`method_rule`] for a call with its input: `readFresh` needs the read
/// grant of the field it names. An unknown field is checked against
/// `profile.read`, then refused as input.
pub fn call_rule(method: &str, input: &Object) -> Option<(&'static str, bool)> {
    if method == READ_FRESH {
        let field = match input.get("field") {
            Some(Value::Str(s)) => s.as_str(),
            _ => "",
        };
        return Some((field_capability(field).unwrap_or("profile.read"), false));
    }
    method_rule(method)
}

/// The read grant covering a projected field.
pub fn field_capability(field: &str) -> Option<&'static str> {
    FIELDS.iter().find(|(f, _)| *f == field).map(|(_, c)| *c)
}

pub fn invalid(message: &'static str) -> Refusal {
    Refusal::new(ErrorCode::InvalidArgument, message)
}

/// Exactly these input fields, each present.
fn exact(input: &Object, fields: &[&str]) -> Result<(), Refusal> {
    if input.keys().any(|k| !fields.contains(&k)) {
        return Err(invalid("unknown input field"));
    }
    if fields.iter().any(|f| input.get(f).is_none()) {
        return Err(invalid("a required input field is missing"));
    }
    Ok(())
}

fn target(input: &Object) -> Result<CharacterId, Refusal> {
    match input.get("targetId") {
        Some(Value::Str(s)) => CharacterId::parse(s).map_err(|_| invalid("targetId is not valid")),
        _ => Err(invalid("targetId must be a string")),
    }
}

fn group(input: &Object) -> Result<GroupId, Refusal> {
    match input.get("groupId") {
        Some(Value::Str(s)) => GroupId::parse(s).map_err(|_| invalid("groupId is not valid")),
        _ => Err(invalid("groupId must be a string")),
    }
}

fn grade(input: &Object, key: &str) -> Result<Grade, Refusal> {
    match input.get(key) {
        Some(Value::Int(n)) => Grade::new(*n).map_err(|_| invalid("grades are from 0 to 255")),
        _ => Err(invalid("grades are integers from 0 to 255")),
    }
}

/// `expectedGrade` for `groups.assign`: an integer or `"absent"`.
fn expected(input: &Object) -> Result<Expected, Refusal> {
    match input.get("expectedGrade") {
        Some(Value::Str(s)) if s == "absent" => Ok(Expected::Absent),
        Some(Value::Int(_)) => grade(input, "expectedGrade").map(Expected::Grade),
        _ => Err(invalid("expectedGrade must be a grade or \"absent\"")),
    }
}

/// Build the executor command for a call, validating its input.
pub fn call_command(
    method: &str,
    at: At,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    let empty = || {
        if input.keys().next().is_some() {
            Err(invalid("input must be empty for this method"))
        } else {
            Ok(())
        }
    };
    let operation = move || operation.ok_or_else(|| invalid("operationId is required"));
    Ok(match method {
        "character.list" => {
            empty()?;
            Command::ListCharacters { at }
        }
        "character.select" => {
            if input.keys().any(|k| k != "characterId") {
                return Err(invalid("unknown input field"));
            }
            let character = match input.get("characterId") {
                Some(Value::Str(s)) => {
                    CharacterId::parse(s).map_err(|_| invalid("characterId is not valid"))?
                }
                _ => return Err(invalid("characterId must be a string")),
            };
            Command::SelectCharacter { at, character }
        }
        "character.logout" => {
            empty()?;
            Command::Deselect { at }
        }
        "character.create" => {
            return crate::identity_ext::create_command(at, resource, input, operation()?);
        }
        "character.setProfile"
        | "character.delete"
        | "data.get"
        | "data.set"
        | "session.save"
        | "session.setState"
        | "moderation.ban"
        | "moderation.unban"
        | "moderation.bans" => {
            return crate::identity_ext::command(
                method,
                at,
                resource,
                input,
                operation().ok(),
                None,
            );
        }
        "operation.get" => {
            empty()?;
            Command::GetOperation {
                at: Some(at),
                resource,
                operation: operation()?,
            }
        }
        "operation.resolve" => {
            empty()?;
            Command::ResolveOperation {
                at: Some(at),
                resource,
                operation: operation()?,
            }
        }
        "operation.recent" => {
            if input.keys().any(|k| k != "cursor") {
                return Err(invalid("unknown input field"));
            }
            let cursor = match input.get("cursor") {
                None => None,
                Some(Value::Str(s)) if !s.is_empty() && s.len() <= 96 => Some(s.clone()),
                _ => return Err(invalid("cursor must be a short string")),
            };
            Command::RecentOperations {
                at,
                resource,
                cursor,
            }
        }
        "groups.assign" => {
            exact(input, &["targetId", "groupId", "grade", "expectedGrade"])?;
            Command::AssignGroup {
                input: AssignGroup {
                    target: target(input)?,
                    group: group(input)?,
                    grade: grade(input, "grade")?,
                    expected: expected(input)?,
                },
                at,
                resource,
                operation: operation()?,
            }
        }
        "groups.remove" => {
            exact(input, &["targetId", "groupId", "expectedGrade"])?;
            Command::RemoveGroup {
                input: RemoveGroup {
                    target: target(input)?,
                    group: group(input)?,
                    expected: grade(input, "expectedGrade")?,
                },
                at,
                resource,
                operation: operation()?,
            }
        }
        "groups.setPrimary" => {
            exact(input, &["groupId"])?;
            Command::SetPrimaryGroup {
                input: SetPrimary {
                    group: group(input)?,
                },
                at,
                resource,
                operation: operation()?,
            }
        }
        "groups.setDuty" => {
            exact(input, &["enabled", "expectedRev"])?;
            let enabled = match input.get("enabled") {
                Some(Value::Bool(b)) => *b,
                _ => return Err(invalid("enabled must be a boolean")),
            };
            let expected_rev = match input.get("expectedRev") {
                Some(Value::Str(s)) => ViewRev::parse(s)
                    .map_err(|_| invalid("expectedRev must be a canonical decimal revision"))?
                    .get(),
                _ => return Err(invalid("expectedRev must be a decimal string")),
            };
            Command::SetDuty {
                at,
                enabled,
                expected_rev,
            }
        }
        "groups.list" => {
            empty()?;
            Command::ListGroups { at }
        }
        "groups.members" => {
            return crate::groups_ext::command(method, Some(at), resource, input, operation().ok());
        }
        "money.transfer" => Command::Transfer {
            input: crate::economy::transfer_input(input)?,
            at,
            resource,
            operation: operation()?,
        },
        "money.balance" => {
            empty()?;
            Command::Balance { at }
        }
        "money.move" | "money.pay" | "money.charge" | "money.history" | "money.groupBalance"
        | "money.groupMove" | "invoice.create" | "invoice.pay" | "invoice.cancel"
        | "invoice.list" => {
            return crate::money_ext::command(method, at, resource, input, operation().ok());
        }
        READ_FRESH => {
            exact(input, &["field"])?;
            let field = match input.get("field") {
                Some(Value::Str(s)) if field_capability(s).is_some() => s.clone(),
                _ => {
                    return Err(invalid(
                        "field must be profile, session, job, groups, balance, inventory, status or accounts",
                    ));
                }
            };
            Command::ReadFresh { at, field }
        }
        "inventory.move" | "inventory.use" => {
            return crate::inventory::command(method, at, resource, input, operation().ok());
        }
        "inventory.list" | "inventory.transfer" | "inventory.drop" | "inventory.give" => {
            return crate::containers::command(method, Some(at), resource, input, operation().ok());
        }
        "status.adjust" => {
            return crate::needs::command(method, at, resource, input, operation().ok());
        }
        "inventory.grant"
        | "inventory.take"
        | "inventory.setMetadata"
        | "inventory.takeItem"
        | "inventory.setBagLimit" => {
            return crate::items::command(method, at, resource, input, operation().ok());
        }
        m if m.starts_with("accounts.") => {
            return crate::accounts::command(method, at, resource, input, operation().ok());
        }
        "vehicle.list" | "vehicle.register" | "vehicle.setStored" | "vehicle.setProps"
        | "vehicle.transfer" | "vehicle.setKeys" => {
            return crate::vehicles::command(method, at, resource, input, operation().ok());
        }
        m if RESOURCE_METHODS.contains(&m) => {
            return Err(invalid("this method takes no sessionId or generation"));
        }
        "shop.offer" | "shop.purchase" => {
            return crate::shop::command(method, at, resource, input, operation().ok());
        }
        "licenses.issue" | "licenses.suspend" | "licenses.revoke" | "data.getAccount"
        | "data.setAccount" => {
            return crate::identity_admin::command(
                method,
                Some(at),
                resource,
                input,
                operation().ok(),
            );
        }
        _ => return Err(Refusal::new(ErrorCode::Unsupported, "unknown method")),
    })
}

/// Build the executor command for a resource-level call (no actor,
/// `methods::RESOURCE_METHODS`, and receipt lookups without a session).
/// `inventory.catalog` and `groups.catalog` need no executor and are
/// answered by the link.
pub fn resource_command(
    method: &str,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    match method {
        "inventory.drops" => crate::containers::command(method, None, resource, input, None),
        "character.lookup" | "moderation.check" => {
            crate::identity_ext::resource_command(method, input)
        }
        "vehicle.get"
        | "vehicle.setStored"
        | "vehicle.setProps"
        | "vehicle.transferAny"
        | "vehicle.registerAny"
        | "vehicle.setPlate"
        | "vehicle.deregister"
        | "vehicles.listByOwner"
        | "vehicles.listOut" => {
            crate::vehicles::resource_command(method, resource, input, operation)
        }
        "inventory.grantTo" | "inventory.takeFrom" | "inventory.listContainer" => {
            crate::container_items::command(method, resource, input, operation)
        }
        "stash.define" | "stash.remove" => {
            crate::stashes_ext::resource_command(method, resource, input, operation)
        }
        "money.setPayroll" => crate::accounts::payroll_command(resource, input, operation),
        "data.getShared" | "data.listShared" | "data.setShared" => {
            crate::world_data::command(method, resource, input, operation)
        }
        "groups.membersAny" | "groups.assignAny" | "groups.removeAny" | "groups.setPrimaryAny" => {
            crate::groups_ext::command(method, None, resource, input, operation)
        }
        "invoice.createAny" | "invoice.cancelAny" => {
            crate::money_ext::resource_command(method, resource, input, operation)
        }
        "money.payAny" | "money.chargeAny" | "money.balanceAny" => {
            crate::money_any::command(method, resource, input, operation)
        }
        m if crate::identity_admin::METHODS.contains(&m)
            && !matches!(m, "data.getAccount" | "data.setAccount") =>
        {
            crate::identity_admin::command(method, None, resource, input, operation)
        }
        "operation.get" | "operation.resolve" => {
            if input.keys().next().is_some() {
                return Err(invalid("input must be empty for this method"));
            }
            let operation = operation.ok_or_else(|| invalid("operationId is required"))?;
            Ok(if method == "operation.get" {
                Command::GetOperation {
                    at: None,
                    resource,
                    operation,
                }
            } else {
                Command::ResolveOperation {
                    at: None,
                    resource,
                    operation,
                }
            })
        }
        m if RESOURCE_METHODS.contains(&m) => Err(Refusal::new(
            ErrorCode::Unsupported,
            "not an executor method",
        )),
        _ => Err(invalid("this method needs sessionId and generation")),
    }
}

/// The group a management command touches, for the resource's filter.
pub fn managed_group(command: &Command) -> Option<&GroupId> {
    match command {
        Command::AssignGroup { input, .. } => Some(&input.group),
        Command::RemoveGroup { input, .. } => Some(&input.group),
        _ => None,
    }
}

/// The resource policy filters beyond grants: `groups.manage` needs the group
/// in `manage_groups`, and a shop call needs its offer in `offers`. A refusal
/// is `FORBIDDEN` before any work is queued.
pub fn allowed(command: &Command, resource: Option<&Resource>) -> Result<(), Refusal> {
    if let Some(group) = managed_group(command)
        && !resource.is_some_and(|r| r.manage_groups.contains(group.as_str()))
    {
        return Err(Refusal::new(
            ErrorCode::Forbidden,
            "the resource may not manage this group",
        ));
    }
    match command {
        Command::Shop(c) => crate::shop::allowed(c, resource),
        _ => Ok(()),
    }
}

/// `groups.list`: memberships with labels and types, the job with duty,
/// the primary of each type, and the view revision a `groups.setDuty` must
/// name.
fn groups_value(view: &GroupView, rev: u64) -> serde_json::Value {
    let groups: Vec<serde_json::Value> = view
        .state
        .memberships
        .iter()
        .map(|m| {
            json!({
                "groupId": m.group.as_str(),
                "label": m.label.as_str(),
                "grade": m.grade.get(),
                "gradeLabel": m.grade_label.as_str(),
                "type": m.kind.as_str(),
                "isBoss": m.boss(),
            })
        })
        .collect();
    // The job as the view projects it, `isBoss` included.
    let job = fsx_core::projection::job(&view.state, view.duty);
    json!({
        "groups": groups,
        "job": job,
        "primaries": fsx_core::projection::primaries(&view.state),
        "rev": rev.to_string(),
    })
}

/// The wire `value` for an executor response, or its error.
pub fn response_value(r: Response) -> Result<serde_json::Value, Refusal> {
    if let Some(v) = crate::money_ext::response_value(&r) {
        return Ok(v);
    }
    match r {
        Response::Bound {
            session,
            generation,
            account_ref,
            slots,
        } => {
            // The redacted account reference and the account's character
            // slots; `ownSlots` for a number set for this account alone.
            let mut v = json!({"sessionId": session.as_str(), "generation": generation.get(),
                "slots": slots.slots.get(), "ownSlots": slots.own});
            if let Some(r) = account_ref {
                v["accountRef"] = r.into();
            }
            Ok(v)
        }
        Response::Characters(list) => Ok(json!({
            "characters": list.iter().map(|c| json!({
                "characterId": c.id.as_str(),
                "slot": c.slot.get(),
                "displayName": c.display_name.as_str(),
            })).collect::<Vec<_>>(),
        })),
        Response::Receipt(r) => Ok(r.to_json()),
        Response::Value(value) => Ok(value),
        Response::Page { items, next } => {
            let mut v = json!({"items": items.iter().map(|r| r.to_json()).collect::<Vec<_>>()});
            if let Some(next) = next {
                v["nextCursor"] = next.into();
            }
            Ok(v)
        }
        Response::Activated { generation } | Response::Selecting { generation } => {
            Ok(json!({"generation": generation.get()}))
        }
        // A repaired view is ready again: `installed` answers `{}`.
        Response::Resumed { .. } => Ok(json!({})),
        Response::Duty { duty, rev } => Ok(json!({"duty": duty, "rev": rev.to_string()})),
        Response::Groups { view, rev } => Ok(groups_value(&view, rev)),
        Response::Fresh { value, rev } => Ok(json!({"value": value, "rev": rev.to_string()})),
        Response::Count(n) => Ok(json!({"count": n})),
        Response::Balance(w) => Ok(crate::economy::balance_value(&w)),
        Response::Inventory {
            version,
            items,
            next,
        } => Ok(crate::inventory::page_value(version, &items, next)),
        Response::Offer(terms) => Ok(crate::shop::offer_value(&terms)),
        Response::Container { page, next } => Ok(crate::containers::page_value(&page, next)),
        Response::Drops { items, next } => Ok(crate::containers::drops_value(&items, next)),
        Response::Vehicles { items, next } => Ok(crate::vehicles::list_value(&items, next)),
        Response::Vehicle(v) => Ok(fsx_core::vehicles::vehicle_json(&v)),
        // The drop timer's internal job never answers a request.
        Response::Expired(_) => Err(Refusal::new(ErrorCode::Unavailable, "unexpected expiry")),
        // Nor does the payroll timer's; money reads were answered above.
        Response::Payroll(_)
        | Response::History { .. }
        | Response::Invoices { .. }
        | Response::GroupBalance { .. } => {
            Err(Refusal::new(ErrorCode::Unavailable, "unexpected payroll"))
        }
        // A snapshot is turned into a `snapshot` frame by the link before
        // it reaches here.
        Response::Snapshot { .. } | Response::Resync { .. } => {
            Err(Refusal::new(ErrorCode::Unavailable, "unexpected snapshot"))
        }
        Response::Refused(r) => Err(r),
    }
}
