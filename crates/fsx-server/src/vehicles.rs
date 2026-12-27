// SPDX-License-Identifier: GPL-3.0-only
//! The vehicles module at the server boundary: the `[vehicles]` settings, the
//! exact input of every `vehicle.*` call, the registration budget and
//! `vehicle.store_any`, the wire values, and the offline operator command
//! `vehicles give`.

use crate::config::{Config, ConfigError, Resource};
use crate::{Failure, log};
use fsx_core::executor::{At, Command, VehicleCommand};
use fsx_core::outcome::Refusal;
use fsx_core::storage::VehicleChange;
use fsx_core::vehicles::{VehicleLookup, VehicleQuery, vehicle_json};
use fsx_domain::groups::{Grade, GroupId};
use fsx_domain::inventory::ContainerLimits;
use fsx_domain::vehicles::{
    GarageId, Keys, Model, Plate, PlatePattern, Props, RegisterVehicle, SetKeys, SetProps,
    SetStored, StorageClass, Stored, TransferVehicle, Vehicle, VehicleClass, VehicleId,
    VehicleOwner, VehicleSettings, VehicleVersion, default_class,
};
use fsx_domain::vehicles_ext::{Deregister, OutOnRestart, RegisterBudget, SetPlate};
use fsx_protocol::{Object, Value};
use fsx_storage::Access;
use fsx_types::{CharacterId, ErrorCode, OperationId, ResourceName};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;

pub(crate) const USAGE: &str = "usage:
  fsx-server vehicles give --config FILE --character ID --model M --reason TEXT --operator NAME";

/// The most garages and storage classes `[vehicles]` may define.
pub const MAX_ENTRIES: usize = 64;

fn fail<T>(msg: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(msg.into()))
}

pub(crate) fn invalid(message: &'static str) -> Refusal {
    Refusal::new(ErrorCode::InvalidArgument, message)
}

/// `[vehicles]`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawVehicles {
    plate_pattern: String,
    #[serde(default)]
    garages: Option<Vec<String>>,
    #[serde(default)]
    storage: BTreeMap<String, RawClass>,
    /// `keep`, `store` or `impound`.
    #[serde(default)]
    out_on_restart: Option<String>,
}

/// `[vehicles.storage.<class>]`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawClass {
    trunk_slots: u32,
    trunk_mass_g: u32,
    glovebox_slots: u32,
    glovebox_mass_g: u32,
}

/// The effective vehicles configuration.
#[derive(Clone, Debug, Serialize)]
pub struct VehiclesConfig {
    pub plate_pattern: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub garages: Vec<String>,
    pub storage: BTreeMap<String, ClassConfig>,
    /// Left out of the digest input at `keep`, the default.
    #[serde(skip_serializing_if = "is_keep", serialize_with = "policy_str")]
    pub out_on_restart: OutOnRestart,
    #[serde(skip)]
    pub settings: VehicleSettings,
}

fn is_keep(p: &OutOnRestart) -> bool {
    *p == OutOnRestart::Keep
}

fn policy_str<S: serde::Serializer>(p: &OutOnRestart, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(p.as_str())
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ClassConfig {
    pub trunk_slots: u32,
    pub trunk_mass_g: u32,
    pub glovebox_slots: u32,
    pub glovebox_mass_g: u32,
}

/// Validate `[vehicles]` against the enabled modules: a plate pattern,
/// storage classes with `default` among them, and optional garages.
pub(crate) fn config(
    raw: Option<RawVehicles>,
    enabled: &[String],
) -> Result<Option<VehiclesConfig>, ConfigError> {
    if !enabled.iter().any(|m| m == "vehicles") {
        if raw.is_some() {
            return fail("vehicles settings need module vehicles, which is not enabled");
        }
        return Ok(None);
    }
    let Some(raw) = raw else {
        return fail("[vehicles] is required when the vehicles module is enabled");
    };
    let plate = PlatePattern::parse(&raw.plate_pattern)
        .map_err(|e| ConfigError(format!("vehicles.plate_pattern: {e}")))?;
    if raw.storage.len() > MAX_ENTRIES {
        return fail("vehicles.storage defines more than 64 classes");
    }
    let mut classes = BTreeMap::new();
    let mut shown = BTreeMap::new();
    for (key, c) in raw.storage {
        let class =
            VehicleClass::parse(&key).map_err(|e| ConfigError(format!("vehicles.storage: {e}")))?;
        let limits = |slots, mass, part: &str| {
            ContainerLimits::new(slots, mass)
                .map_err(|e| ConfigError(format!("vehicles.storage.{class}.{part}: {e}")))
        };
        classes.insert(
            class.clone(),
            StorageClass {
                trunk: limits(c.trunk_slots, c.trunk_mass_g, "trunk")?,
                glovebox: limits(c.glovebox_slots, c.glovebox_mass_g, "glovebox")?,
            },
        );
        shown.insert(
            key,
            ClassConfig {
                trunk_slots: c.trunk_slots,
                trunk_mass_g: c.trunk_mass_g,
                glovebox_slots: c.glovebox_slots,
                glovebox_mass_g: c.glovebox_mass_g,
            },
        );
    }
    if !classes.contains_key(&default_class()) {
        return fail("vehicles.storage.default is required");
    }
    let raw_garages = raw.garages.unwrap_or_default();
    if raw_garages.len() > MAX_ENTRIES {
        return fail("vehicles.garages lists more than 64 garages");
    }
    let mut garages = Vec::new();
    for g in &raw_garages {
        let id = GarageId::parse(g).map_err(|e| ConfigError(format!("vehicles.garages: {e}")))?;
        if garages.contains(&id) {
            return fail(format!("vehicles.garages: {id} is listed twice"));
        }
        garages.push(id);
    }
    let out_on_restart = match raw.out_on_restart.as_deref() {
        None => OutOnRestart::Keep,
        Some(p) => OutOnRestart::parse(p).ok_or_else(|| {
            ConfigError("vehicles.out_on_restart is keep, store or impound".into())
        })?,
    };
    Ok(Some(VehiclesConfig {
        plate_pattern: raw.plate_pattern,
        garages: raw_garages,
        storage: shown,
        out_on_restart,
        settings: VehicleSettings {
            plate,
            classes,
            garages,
        },
    }))
}

pub(crate) fn fields(input: &Object, allowed: &[&str], required: &[&str]) -> Result<(), Refusal> {
    if input.keys().any(|k| !allowed.contains(&k)) {
        return Err(invalid("unknown input field"));
    }
    if required.iter().any(|f| input.get(f).is_none()) {
        return Err(invalid("a required input field is missing"));
    }
    Ok(())
}

pub(crate) fn string<'a>(input: &'a Object, name: &str) -> Option<&'a str> {
    match input.get(name) {
        Some(Value::Str(s)) => Some(s),
        _ => None,
    }
}

pub(crate) fn vehicle_id(input: &Object) -> Result<VehicleId, Refusal> {
    string(input, "vehicleId")
        .and_then(|s| VehicleId::parse(s).ok())
        .ok_or_else(|| invalid("vehicleId must be 1-64 letters, digits, underscores or hyphens"))
}

pub(crate) fn expected(input: &Object) -> Result<VehicleVersion, Refusal> {
    string(input, "expectedVersion")
        .and_then(|s| VehicleVersion::parse(s).ok())
        .ok_or_else(|| invalid("expectedVersion must be a positive canonical decimal string"))
}

pub(crate) fn stored(input: &Object) -> Result<Option<Stored>, Refusal> {
    match input.get("stored") {
        None => Ok(None),
        Some(Value::Str(s)) => Stored::parse(s)
            .map(Some)
            .map_err(|_| invalid("stored is garage:<id>, impound or out")),
        Some(_) => Err(invalid("stored must be a string")),
    }
}

pub(crate) fn props(input: &Object) -> Result<Option<Props>, Refusal> {
    let Some(v) = input.get("props") else {
        return Ok(None);
    };
    crate::items::plain(v)
        .ok_or(fsx_domain::vehicles::InputError::Props)
        .and_then(Props::new)
        .map(Some)
        .map_err(|e| match e {
            fsx_domain::vehicles::InputError::PropsSize => {
                invalid("props must be at most 4096 bytes of JSON")
            }
            _ => invalid(
                "props is an object of strings, non-negative integers, booleans, arrays and objects",
            ),
        })
}

pub(crate) fn model(input: &Object) -> Result<Model, Refusal> {
    string(input, "model")
        .and_then(|s| Model::parse(s).ok())
        .ok_or_else(|| invalid("model must be 1-32 characters of a-z 0-9 _"))
}

pub(crate) fn class(input: &Object) -> Result<Option<VehicleClass>, Refusal> {
    match input.get("class") {
        None => Ok(None),
        Some(Value::Str(s)) => VehicleClass::parse(s)
            .map(Some)
            .map_err(|_| invalid("class must be 1-32 characters of a-z 0-9 _")),
        Some(_) => Err(invalid("class must be a string")),
    }
}

pub(crate) fn plate(input: &Object) -> Result<Plate, Refusal> {
    string(input, "plate")
        .and_then(|p| Plate::parse(p).ok())
        .ok_or_else(|| invalid("a plate is 1-8 capital letters, digits or inner spaces"))
}

/// `vehicle.setProps`, with a session or without one.
fn set_props(input: &Object) -> Result<VehicleChange, Refusal> {
    const ALL: [&str; 3] = ["vehicleId", "props", "expectedVersion"];
    fields(input, &ALL, &ALL)?;
    Ok(VehicleChange::Props(SetProps {
        vehicle: vehicle_id(input)?,
        props: props(input)?.ok_or_else(|| invalid("props is required"))?,
        expected: expected(input)?,
    }))
}

/// The new owner of a transfer: exactly one of `toCharacterId` and
/// `toGroupId`, `minGrade` only with a group.
pub(crate) fn recipient(input: &Object) -> Result<VehicleOwner, Refusal> {
    match (
        character(input, "toCharacterId")?,
        group_owner(input, "toGroupId")?,
    ) {
        (Some(c), None) if input.get("minGrade").is_none() => Ok(VehicleOwner::Character(c)),
        (None, Some((group, min_grade))) => Ok(VehicleOwner::Group { group, min_grade }),
        _ => Err(invalid("give exactly one of toCharacterId and toGroupId")),
    }
}

pub(crate) fn character(input: &Object, name: &str) -> Result<Option<CharacterId>, Refusal> {
    match input.get(name) {
        None => Ok(None),
        Some(Value::Str(s)) => CharacterId::parse(s)
            .map(Some)
            .map_err(|_| invalid("a character ID is not valid")),
        Some(_) => Err(invalid("character IDs are strings")),
    }
}

fn cursor(input: &Object) -> Result<Option<String>, Refusal> {
    match input.get("cursor") {
        None => Ok(None),
        Some(Value::Str(s)) if !s.is_empty() && s.len() <= 96 => Ok(Some(s.clone())),
        _ => Err(invalid("cursor must be a short string")),
    }
}

/// The executor command for a `vehicle.*` call with a session, with its
/// input validated. Budgets and `store_any` are filled in by [`resolve`].
pub(crate) fn command(
    method: &str,
    at: At,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    let operation = move || operation.ok_or_else(|| invalid("operationId is required"));
    let change = |change: VehicleChange, operation: OperationId| VehicleCommand::Change {
        at: at.clone(),
        resource: resource.clone(),
        operation,
        change,
        store_any: false,
    };
    Ok(match method {
        "vehicle.list" => {
            fields(input, &["cursor"], &[])?;
            VehicleCommand::List {
                at: at.clone(),
                cursor: cursor(input)?,
            }
        }
        "vehicle.register" => {
            fields(
                input,
                &[
                    "characterId",
                    "groupId",
                    "minGrade",
                    "model",
                    "props",
                    "class",
                    "stored",
                ],
                &["model"],
            )?;
            let group = group_owner(input, "groupId")?;
            if group.is_some() && input.get("characterId").is_some() {
                return Err(invalid("give at most one of characterId and groupId"));
            }
            VehicleCommand::Register {
                input: RegisterVehicle {
                    character: character(input, "characterId")?,
                    group,
                    model: model(input)?,
                    props: props(input)?,
                    class: class(input)?,
                    stored: stored(input)?,
                },
                at: at.clone(),
                resource: resource.clone(),
                operation: operation()?,
                budget: RegisterBudget::per_model(0),
            }
        }
        "vehicle.setStored" => {
            const ALL: [&str; 3] = ["vehicleId", "stored", "expectedVersion"];
            fields(input, &ALL, &ALL)?;
            change(
                VehicleChange::Store(SetStored {
                    vehicle: vehicle_id(input)?,
                    stored: stored(input)?.ok_or_else(|| invalid("stored is required"))?,
                    expected: expected(input)?,
                }),
                operation()?,
            )
        }
        "vehicle.setProps" => change(set_props(input)?, operation()?),
        "vehicle.transfer" => {
            fields(
                input,
                &[
                    "vehicleId",
                    "toCharacterId",
                    "toGroupId",
                    "minGrade",
                    "expectedVersion",
                ],
                &["vehicleId", "expectedVersion"],
            )?;
            change(
                VehicleChange::Transfer(TransferVehicle {
                    vehicle: vehicle_id(input)?,
                    to: recipient(input)?,
                    expected: expected(input)?,
                }),
                operation()?,
            )
        }
        "vehicle.setKeys" => {
            const ALL: [&str; 3] = ["vehicleId", "keys", "expectedVersion"];
            fields(input, &ALL, &ALL)?;
            let bad = || invalid("keys are at most 8 distinct character IDs");
            let Some(Value::Arr(list)) = input.get("keys") else {
                return Err(bad());
            };
            let ids = list
                .iter()
                .map(|v| match v {
                    Value::Str(s) => CharacterId::parse(s).map_err(|_| bad()),
                    _ => Err(bad()),
                })
                .collect::<Result<Vec<_>, _>>()?;
            change(
                VehicleChange::Keys(SetKeys {
                    vehicle: vehicle_id(input)?,
                    keys: Keys::new(ids).map_err(|_| bad())?,
                    expected: expected(input)?,
                }),
                operation()?,
            )
        }
        _ => return Err(Refusal::new(ErrorCode::Unsupported, "unknown method")),
    }
    .into())
}

/// A group owner: the group in `key` and `minGrade` (default 0), when the
/// group is given; `minGrade` without a group is refused.
pub(crate) fn group_owner(input: &Object, key: &str) -> Result<Option<(GroupId, Grade)>, Refusal> {
    let grade = match input.get("minGrade") {
        None => None,
        Some(Value::Int(n)) => {
            Some(Grade::new(*n).map_err(|_| invalid("minGrade is a grade from 0 to 255"))?)
        }
        Some(_) => return Err(invalid("minGrade is a grade from 0 to 255")),
    };
    match (string(input, key), input.get(key)) {
        (Some(g), _) => {
            let group = GroupId::parse(g).map_err(|_| invalid("a group ID is not valid"))?;
            let min = match grade {
                Some(g) => g,
                None => Grade::new(0).map_err(|_| invalid("minGrade is a grade from 0 to 255"))?,
            };
            Ok(Some((group, min)))
        }
        (None, Some(_)) => Err(invalid("a group ID is a string")),
        (None, None) if grade.is_some() => Err(invalid("minGrade needs a group")),
        (None, None) => Ok(None),
    }
}

/// The resource-level vehicle calls: `vehicle.get` (exactly one of
/// `vehicleId` and `plate`), `vehicle.setStored` without a session,
/// `vehicle.setPlate`, `vehicle.deregister`, `vehicles.listByOwner` and
/// `vehicles.listOut`, and `vehicle.setProps` without a session,
/// `vehicle.transferAny` and `vehicle.registerAny`.
pub(crate) fn resource_command(
    method: &str,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    let operation = move || operation.ok_or_else(|| invalid("operationId is required"));
    let change = |change: VehicleChange, operation: OperationId| VehicleCommand::ChangeAny {
        resource: resource.clone(),
        operation,
        change,
        store_any: false,
    };
    Ok(match method {
        "vehicle.get" => return get_command(input),
        "vehicle.setStored" => {
            const ALL: [&str; 3] = ["vehicleId", "stored", "expectedVersion"];
            fields(input, &ALL, &ALL)?;
            change(
                VehicleChange::Store(SetStored {
                    vehicle: vehicle_id(input)?,
                    stored: stored(input)?.ok_or_else(|| invalid("stored is required"))?,
                    expected: expected(input)?,
                }),
                operation()?,
            )
        }
        "vehicle.setProps" => change(set_props(input)?, operation()?),
        "vehicle.transferAny" => change(crate::vehicles_any::transfer(input)?, operation()?),
        "vehicle.registerAny" => crate::vehicles_any::register(resource, input, operation()?)?,
        "vehicle.setPlate" => {
            const ALL: [&str; 3] = ["vehicleId", "plate", "expectedVersion"];
            fields(input, &ALL, &ALL)?;
            change(
                VehicleChange::Plate(SetPlate {
                    vehicle: vehicle_id(input)?,
                    plate: plate(input)?,
                    expected: expected(input)?,
                }),
                operation()?,
            )
        }
        "vehicle.deregister" => {
            const ALL: [&str; 2] = ["vehicleId", "expectedVersion"];
            fields(input, &ALL, &ALL)?;
            change(
                VehicleChange::Deregister(Deregister {
                    vehicle: vehicle_id(input)?,
                    expected: expected(input)?,
                }),
                operation()?,
            )
        }
        "vehicles.listByOwner" => {
            fields(input, &["characterId", "groupId", "cursor"], &[])?;
            let query = match (character(input, "characterId")?, string(input, "groupId")) {
                (Some(c), None) if input.get("groupId").is_none() => VehicleQuery::Character(c),
                (None, Some(g)) => VehicleQuery::Group(
                    GroupId::parse(g).map_err(|_| invalid("a group ID is not valid"))?,
                ),
                _ => return Err(invalid("give exactly one of characterId and groupId")),
            };
            VehicleCommand::ListBy {
                query,
                cursor: cursor(input)?,
            }
        }
        "vehicles.listOut" => {
            fields(input, &["cursor"], &[])?;
            VehicleCommand::ListBy {
                query: VehicleQuery::Out,
                cursor: cursor(input)?,
            }
        }
        _ => return Err(Refusal::new(ErrorCode::Unsupported, "unknown method")),
    }
    .into())
}

/// `vehicle.get`: exactly one of `vehicleId` and `plate`.
fn get_command(input: &Object) -> Result<Command, Refusal> {
    fields(input, &["vehicleId", "plate"], &[])?;
    let by = match (input.get("vehicleId"), string(input, "plate")) {
        (Some(_), None) => VehicleLookup::Id(vehicle_id(input)?),
        (None, Some(p)) => VehicleLookup::Plate(
            Plate::parse(p)
                .map_err(|_| invalid("a plate is 1-8 capital letters, digits or inner spaces"))?,
        ),
        _ => return Err(invalid("give exactly one of vehicleId and plate")),
    };
    Ok(VehicleCommand::Get { by }.into())
}

/// A registration's class and garage are configured.
fn placement(
    settings: Option<&VehicleSettings>,
    class: Option<&VehicleClass>,
    stored: Option<&Stored>,
) -> Result<(), Refusal> {
    let Some(s) = settings else { return Ok(()) };
    if class.is_some_and(|c| !s.classes.contains_key(c)) {
        return Err(invalid("class is not a configured storage class"));
    }
    if stored.is_some_and(|st| !s.knows(st)) {
        return Err(invalid("stored names a garage that is not configured"));
    }
    Ok(())
}

/// The resource's budget for `model`: its own `vehicles_per_hour` entry,
/// else the `*` entry, one total for every model without an entry.
/// `FORBIDDEN` without either.
fn register_budget(resource: Option<&Resource>, model: &Model) -> Result<RegisterBudget, Refusal> {
    let table = resource.map(|r| &r.budgets.vehicles_per_hour);
    let entry = |key: &str| table.and_then(|t| t.get(key)).copied();
    entry(model.as_str())
        .map(RegisterBudget::per_model)
        .or_else(|| entry(RegisterBudget::TOTAL).map(RegisterBudget::total))
        .ok_or(Refusal::new(
            ErrorCode::Forbidden,
            "the resource has no registration budget for this model",
        ))
}

/// Fill a registration's budget from the resource's `vehicles_per_hour`
/// (a model without an entry or `*` is `FORBIDDEN`) after checking its class and
/// garage against `[vehicles]`, and a change's `store_any` from the
/// resource's `vehicle.store_any` grant; `vehicle.setProps` without a
/// session needs `vehicle.update_any`. Other commands pass unchanged.
pub(crate) fn resolve(
    command: Command,
    resource: Option<&Resource>,
    cfg: &Config,
) -> Result<Command, Refusal> {
    let Command::Vehicles(c) = command else {
        return Ok(command);
    };
    let settings = cfg.vehicles.as_ref().map(|v| &v.settings);
    Ok(match *c {
        VehicleCommand::Register {
            at,
            resource: name,
            operation,
            input,
            ..
        } => {
            placement(settings, input.class.as_ref(), input.stored.as_ref())?;
            let budget = register_budget(resource, &input.model)?;
            VehicleCommand::Register {
                at,
                resource: name,
                operation,
                input,
                budget,
            }
            .into()
        }
        VehicleCommand::RegisterAny {
            resource: name,
            operation,
            input,
            ..
        } => {
            placement(settings, input.class.as_ref(), input.stored.as_ref())?;
            let budget = register_budget(resource, &input.model)?;
            VehicleCommand::RegisterAny {
                resource: name,
                operation,
                input,
                budget,
            }
            .into()
        }
        VehicleCommand::Change {
            at,
            resource: name,
            operation,
            change,
            ..
        } => {
            if let (VehicleChange::Store(st), Some(s)) = (&change, settings)
                && !s.knows(&st.stored)
            {
                return Err(invalid("stored names a garage that is not configured"));
            }
            VehicleCommand::Change {
                at,
                resource: name,
                operation,
                change,
                store_any: resource.is_some_and(|r| r.grants.contains("vehicle.store_any")),
            }
            .into()
        }
        VehicleCommand::ChangeAny {
            resource: name,
            operation,
            change,
            ..
        } => {
            let holds = |grant: &str| resource.is_some_and(|r| r.grants.contains(grant));
            let store_any = holds("vehicle.store_any");
            if matches!(change, VehicleChange::Props(_)) && !holds("vehicle.update_any") {
                return Err(Refusal::new(
                    ErrorCode::Forbidden,
                    "vehicle.setProps without a session needs the vehicle.update_any grant",
                ));
            }
            if let VehicleChange::Store(st) = &change {
                // Without a session the grant is the only authority.
                if !store_any {
                    return Err(Refusal::new(
                        ErrorCode::Forbidden,
                        "vehicle.setStored without a session needs the vehicle.store_any grant",
                    ));
                }
                if settings.is_some_and(|s| !s.knows(&st.stored)) {
                    return Err(invalid("stored names a garage that is not configured"));
                }
            }
            VehicleCommand::ChangeAny {
                resource: name,
                operation,
                change,
                store_any,
            }
            .into()
        }
        other => other.into(),
    })
}

/// The wire `value` of one `vehicle.list` page.
pub(crate) fn list_value(items: &[Vehicle], next: Option<String>) -> serde_json::Value {
    let mut v = json!({"items": items.iter().map(vehicle_json).collect::<Vec<_>>()});
    if let Some(next) = next {
        v["nextCursor"] = next.into();
    }
    v
}

/// `fsx-server vehicles ...`.
pub(crate) fn cli(args: &[String]) -> Result<serde_json::Value, Failure> {
    match args.first().map(String::as_str) {
        Some("give") => {
            let (cfg, flags) = crate::load(&args[1..], &GIVE_FLAGS)?;
            give_command(&cfg, &flags)
        }
        _ => Err(Failure::Usage(USAGE.into())),
    }
}

pub(crate) const GIVE_FLAGS: [&str; 4] = ["--character", "--model", "--reason", "--operator"];

fn one<'a>(flags: &'a [String], name: &str) -> Result<&'a str, Failure> {
    let mut found = flags
        .iter()
        .filter_map(|f| f.strip_prefix(name).and_then(|rest| rest.strip_prefix('=')));
    match (found.next(), found.next()) {
        (Some(v), None) => Ok(v),
        (Some(_), Some(_)) => Err(Failure::Usage(format!("{name} given twice"))),
        (None, _) => Err(Failure::Usage(format!("{name} is required\n{USAGE}"))),
    }
}

/// Register a vehicle for a character: offline, audited, idempotent by
/// character, model and reason like `inventory issue`.
fn give_command(cfg: &Config, flags: &[String]) -> Result<serde_json::Value, Failure> {
    let character = CharacterId::parse(one(flags, "--character")?)
        .map_err(|e| Failure::Usage(format!("--character: {e}")))?;
    let model = Model::parse(one(flags, "--model")?)
        .map_err(|e| Failure::Usage(format!("--model: {e}")))?;
    let reason = fsx_domain::inventory::Note::parse(one(flags, "--reason")?)
        .map_err(|e| Failure::Usage(format!("--reason: {e}")))?;
    let operator = crate::operator(flags)?;
    let Some(vehicles) = &cfg.vehicles else {
        return Err(Failure::Refused(
            "the vehicles module is not enabled in this config".into(),
        ));
    };
    let (lock, mut conn) = crate::open_owned(cfg, Access::ReadWrite)?;
    let info = fsx_storage::identify(&conn, &cfg.world)?;
    let now = crate::unix_now();
    let given = fsx_storage::offline::grant(&mut conn, |tx| {
        let given = fsx_storage::vehicles::give(
            tx,
            &info.era,
            &vehicles.settings,
            &character,
            &model,
            reason.as_str(),
            &operator,
            now,
        )?;
        let wrote = !given.duplicate;
        Ok((given, wrote))
    })?;
    drop(conn);
    drop(lock);
    if !given.duplicate {
        log::event(
            "vehicles.given",
            json!({"sequence": given.sequence, "model": model.as_str()}),
        );
    }
    Ok(json!({
        "ok": true,
        "world": cfg.world.as_str(),
        "characterId": character.as_str(),
        "operator": operator.as_str(),
        "operationId": given.operation.as_str(),
        "sequence": given.sequence.to_string(),
        "duplicate": given.duplicate,
        "vehicle": given.result,
    }))
}
