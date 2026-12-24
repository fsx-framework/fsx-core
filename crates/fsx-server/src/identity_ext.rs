// SPDX-License-Identifier: GPL-3.0-only
//! Server config, wire parsing, policy filters and operator CLI for the
//! Identity extensions at the server boundary.

use crate::calls::invalid;
use crate::config::{Config, ConfigError, Resource};
use crate::{Failure, USAGE, flag, load, operator, unix_now_ms};
use fsx_core::executor::{At, Command, IdentityCommand};
use fsx_core::identity::BanFilter;
use fsx_core::outcome::Refusal;
use fsx_domain::admin::Slots;
use fsx_domain::containers::{Bucket, Centimetres, Position};
use fsx_domain::data::{DataKey, DataValue, DataVersion, Namespace, PAGE};
use fsx_domain::identity::{CreateCharacter, DisplayName, Slot};
use fsx_domain::inventory::ItemId;
use fsx_domain::moderation::{
    Ban, BanDuration, BanId, BanReason, BanTarget, MAX_IDENTIFIERS, Rank, StaffDef,
    StaffIdentifier, StaffRole, Unban,
};
use fsx_domain::profile::{
    AgeRule, DEFAULT_MAX_AGE, DEFAULT_MIN_AGE, Date, DeleteCharacter, Gender, Height, Lookup,
    MAX_NUMBER_KINDS, NamePart, Nationality, NumberKind, NumberPattern, Profile, PublicNumber,
    SetProfile,
};
use fsx_domain::session::{Heading, Placement, SaveSession, SetSessionState};
use fsx_protocol::{Object, Value};
use fsx_storage::identity_ext::{Settings, Starter, moderation};
use fsx_types::{AccountId, Amount, CharacterId, ErrorCode, OperationId, ResourceName};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawIdentity {
    #[serde(default)]
    pub character_slots: Option<u32>,
    #[serde(default)]
    pub profile: Option<RawProfile>,
    #[serde(default)]
    pub numbers: BTreeMap<String, RawNumber>,
    #[serde(default)]
    pub starter: Option<RawStarter>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawProfile {
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub min_age: Option<u32>,
    #[serde(default)]
    pub max_age: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawNumber {
    pub pattern: String,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawStarter {
    #[serde(default)]
    pub items: BTreeMap<String, u32>,
    #[serde(default)]
    pub money: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawStaff {
    pub identifiers: Vec<String>,
    pub rank: u32,
}

/// Effective validated identity config.
#[derive(Clone, Debug, Default, Serialize)]
pub struct IdentityConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub character_slots: Option<u32>,
    pub profile_required: bool,
    pub min_age: u32,
    pub max_age: u32,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub numbers: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub starter_items: BTreeMap<String, u32>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub starter_money: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub staff_ranks: BTreeMap<String, u32>,
    #[serde(skip)]
    pub settings: Settings,
}

impl IdentityConfig {
    pub fn is_default(&self) -> bool {
        self.character_slots.is_none()
            && !self.profile_required
            && self.min_age == DEFAULT_MIN_AGE
            && self.max_age == DEFAULT_MAX_AGE
            && self.numbers.is_empty()
            && self.starter_items.is_empty()
            && self.starter_money.is_empty()
            && self.staff_ranks.is_empty()
    }
}

pub fn config(
    raw_id: Option<RawIdentity>,
    raw_staff: BTreeMap<String, RawStaff>,
    enabled: &[String],
    inventory: Option<&crate::inventory::InventoryConfig>,
    money: &crate::money_ext::MoneyConfig,
) -> Result<IdentityConfig, ConfigError> {
    let raw = raw_id.unwrap_or_default();
    let character_slots = match raw.character_slots {
        None => Slots::default(),
        Some(n) => Slots::new(n)
            .map_err(|_| ConfigError("identity.character_slots must be from 1 to 16".into()))?,
    };
    let prof = raw.profile.unwrap_or_default();
    let min_age = prof.min_age.unwrap_or(DEFAULT_MIN_AGE);
    let max_age = prof.max_age.unwrap_or(DEFAULT_MAX_AGE);
    let age_rule = AgeRule::new(min_age, max_age)
        .map_err(|e| ConfigError(format!("identity.profile: {e}")))?;

    if raw.numbers.len() > MAX_NUMBER_KINDS {
        return Err(ConfigError(format!(
            "identity.numbers: at most {MAX_NUMBER_KINDS} kinds are allowed"
        )));
    }
    let mut numbers = BTreeMap::new();
    let mut number_defs = Vec::with_capacity(raw.numbers.len());
    for (k, v) in raw.numbers {
        let kind =
            NumberKind::parse(&k).map_err(|e| ConfigError(format!("identity.numbers.{k}: {e}")))?;
        let pattern = NumberPattern::parse(&v.pattern)
            .map_err(|e| ConfigError(format!("identity.numbers.{k}.pattern: {e}")))?;
        numbers.insert(k, v.pattern);
        number_defs.push((kind, pattern));
    }

    let starter_raw = raw.starter.unwrap_or_default();
    let mut starter_items_map = BTreeMap::new();
    let mut starter_items = Vec::new();
    if !starter_raw.items.is_empty() {
        let Some(inv) = inventory else {
            return Err(ConfigError(
                "identity.starter.items requires the inventory module".into(),
            ));
        };
        let mut plan_input = Vec::new();
        for (item_str, qty) in starter_raw.items {
            if qty == 0 {
                return Err(ConfigError(format!(
                    "identity.starter.items.{item_str}: quantity must be at least 1"
                )));
            }
            let item = ItemId::parse(&item_str)
                .map_err(|e| ConfigError(format!("identity.starter.items.{item_str}: {e}")))?;
            let Some(def) = inv.catalog.items.iter().find(|d| d.id == item) else {
                return Err(ConfigError(format!(
                    "identity.starter.items.{item_str}: unknown item"
                )));
            };
            // A unique item's units are instances that only inventory.grant
            // mints, under a budget.
            if def.spec.is_unique() {
                return Err(ConfigError(format!(
                    "identity.starter.items.{item_str}: {item_str} is unique; starter items are fungible only"
                )));
            }
            plan_input.push((item.clone(), def.spec, qty));
            starter_items_map.insert(item_str, qty);
            starter_items.push((item, qty));
        }
        fsx_domain::profile::plan_starter(inv.catalog.bag, &plan_input).map_err(|_| {
            ConfigError("identity.starter.items: items do not fit in a new character's bag".into())
        })?;
    }

    let mut starter_money = Vec::new();
    let mut starter_money_cfg = BTreeMap::new();
    if !starter_raw.money.is_empty() && !enabled.iter().any(|e| e == "economy") {
        return Err(ConfigError(
            "identity.starter.money requires the economy module".into(),
        ));
    }
    // Any configured account kind: `[economy.accounts]`, or the one implicit
    // default kind without it.
    let mut total = 0u64;
    for (kind_str, m) in starter_raw.money {
        let kind = fsx_domain::money::AccountKind::parse(&kind_str)
            .ok()
            .filter(|k| money.money.kinds.get(k).is_some())
            .ok_or_else(|| {
                ConfigError(format!(
                    "identity.starter.money.{kind_str:.32}: not a configured account kind"
                ))
            })?;
        let amount = Amount::parse(&m).map_err(|_| {
            ConfigError(format!(
                "identity.starter.money.{kind_str}: must be a positive minor-unit amount"
            ))
        })?;
        total = total
            .checked_add(amount.get())
            .filter(|t| Amount::new(*t).is_ok())
            .ok_or_else(|| {
                ConfigError(
                    "identity.starter.money: the amounts together exceed the amount limit".into(),
                )
            })?;
        starter_money.push((kind, amount));
        starter_money_cfg.insert(kind_str, amount.to_string());
    }

    let mut staff_ranks = BTreeMap::new();
    let mut staff_defs = Vec::with_capacity(raw_staff.len());
    for (role_str, s) in raw_staff {
        let role = StaffRole::parse(&role_str)
            .map_err(|e| ConfigError(format!("staff.{role_str}: {e}")))?;
        let rank =
            Rank::new(s.rank).map_err(|e| ConfigError(format!("staff.{role_str}.rank: {e}")))?;
        if s.identifiers.len() > MAX_IDENTIFIERS {
            return Err(ConfigError(format!(
                "staff.{role_str}.identifiers: at most {MAX_IDENTIFIERS} entries"
            )));
        }
        let mut ids = Vec::with_capacity(s.identifiers.len());
        for raw_id in s.identifiers {
            let id = StaffIdentifier::parse(&raw_id)
                .map_err(|e| ConfigError(format!("staff.{role_str}.identifiers: {e}")))?;
            ids.push(id);
        }
        staff_ranks.insert(role_str, rank.get());
        staff_defs.push(StaffDef {
            role,
            rank,
            identifiers: ids,
        });
    }

    Ok(IdentityConfig {
        character_slots: raw.character_slots,
        profile_required: prof.required,
        min_age: age_rule.min(),
        max_age: age_rule.max(),
        numbers,
        starter_items: starter_items_map,
        starter_money: starter_money_cfg,
        staff_ranks,
        settings: Settings {
            profile_age: age_rule,
            profile_required: prof.required,
            character_slots,
            numbers: number_defs,
            starter: Starter {
                items: starter_items,
                money: starter_money,
            },
            staff: staff_defs,
        },
    })
}

pub fn data_read_filter(
    name: &str,
    raw: Option<Vec<String>>,
) -> Result<BTreeSet<String>, ConfigError> {
    let mut out = BTreeSet::new();
    let Some(list) = raw else {
        return Ok(out);
    };
    for ns in list {
        let parsed = Namespace::parse(&ns)
            .map_err(|_| ConfigError(format!("resources.{name}.data_read: invalid namespace")))?;
        out.insert(parsed.as_str().to_owned());
    }
    Ok(out)
}

pub(crate) fn exact_or_subset(
    input: &Object,
    required: &[&str],
    optional: &[&str],
) -> Result<(), Refusal> {
    if input
        .keys()
        .any(|k| !required.contains(&k) && !optional.contains(&k))
    {
        return Err(invalid("unknown input field"));
    }
    if required.iter().any(|f| input.get(f).is_none()) {
        return Err(invalid("a required input field is missing"));
    }
    Ok(())
}

fn parse_profile(v: &Value) -> Result<Profile, Refusal> {
    let Value::Obj(obj) = v else {
        return Err(invalid("profile must be an object"));
    };
    exact_or_subset(
        obj,
        &["firstName", "lastName", "birthDate", "gender"],
        &["nationality", "heightCm"],
    )?;
    let str_field = |k: &str| match obj.get(k) {
        Some(Value::Str(s)) => Ok(s.as_str()),
        _ => Err(invalid("profile string field missing or invalid")),
    };
    let first =
        NamePart::parse(str_field("firstName")?).map_err(|_| invalid("firstName is not valid"))?;
    let last =
        NamePart::parse(str_field("lastName")?).map_err(|_| invalid("lastName is not valid"))?;
    let birth = Date::parse(str_field("birthDate")?)
        .map_err(|_| invalid("birthDate must be YYYY-MM-DD"))?;
    let gender = Gender::parse(str_field("gender")?)
        .map_err(|_| invalid("gender must be male, female or nonbinary"))?;
    let nationality = match obj.get("nationality") {
        None | Some(Value::Null) => None,
        Some(Value::Str(s)) => {
            Some(Nationality::parse(s).map_err(|_| invalid("nationality is not valid"))?)
        }
        _ => return Err(invalid("nationality must be a string")),
    };
    let height = match obj.get("heightCm") {
        None | Some(Value::Null) => None,
        Some(Value::Int(n)) => {
            Some(Height::new(*n).map_err(|_| invalid("heightCm must be from 120 to 220"))?)
        }
        _ => return Err(invalid("heightCm must be an integer")),
    };
    Ok(Profile {
        first,
        last,
        birth,
        gender,
        nationality,
        height,
    })
}

/// Convert a protocol Value into canonical JSON text (sorted object keys,
/// compact encoding) for the character data store.
pub(crate) fn canonical_json(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
        Value::Int(n) => n.to_string(),
        Value::Str(s) => serde_json::to_string(s).unwrap_or_default(),
        Value::Arr(items) => {
            let parts: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Obj(obj) => {
            let mut entries: Vec<(&str, &Value)> = obj.iter().collect();
            entries.sort_by_key(|(k, _)| *k);
            let parts: Vec<String> = entries
                .into_iter()
                .map(|(k, val)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap_or_default(),
                        canonical_json(val)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

pub fn create_command(
    at: At,
    resource: ResourceName,
    input: &Object,
    operation: OperationId,
) -> Result<Command, Refusal> {
    exact_or_subset(input, &["slot"], &["displayName", "profile"])?;
    let slot = match input.get("slot") {
        Some(Value::Int(n)) => Slot::new(*n).map_err(|_| invalid("slot must be from 1 to 16"))?,
        _ => return Err(invalid("slot must be an integer")),
    };
    if let Some(p) = input.get("profile") {
        let profile = parse_profile(p)?;
        let display_name = match input.get("displayName") {
            Some(Value::Str(s)) => {
                DisplayName::parse(s).map_err(|_| invalid("displayName is not valid"))?
            }
            None => profile
                .display_name()
                .map_err(|_| invalid("First Last exceeds 48 characters; give displayName"))?,
            _ => return Err(invalid("displayName must be a string")),
        };
        Ok(IdentityCommand::CreateProfiled {
            at,
            resource,
            operation,
            input: CreateCharacter { slot, display_name },
            profile,
        }
        .into())
    } else {
        let display_name = match input.get("displayName") {
            Some(Value::Str(s)) => {
                DisplayName::parse(s).map_err(|_| invalid("displayName is not valid"))?
            }
            _ => return Err(invalid("displayName must be a string")),
        };
        Ok(Command::CreateCharacter {
            at,
            resource,
            operation,
            input: CreateCharacter { slot, display_name },
        })
    }
}

pub fn command(
    method: &str,
    at: At,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
    grants: Option<&BTreeSet<String>>,
) -> Result<Command, Refusal> {
    let op = move || operation.ok_or_else(|| invalid("operationId is required"));
    let has = |cap: &str| grants.is_some_and(|g| g.contains(cap));
    Ok(match method {
        "character.setProfile" => {
            exact_or_subset(input, &["characterId", "profile"], &[])?;
            let character = match input.get("characterId") {
                Some(Value::Str(s)) => {
                    CharacterId::parse(s).map_err(|_| invalid("characterId is not valid"))?
                }
                _ => return Err(invalid("characterId must be a string")),
            };
            let profile = parse_profile(input.get("profile").unwrap())?;
            IdentityCommand::SetProfile {
                at,
                resource,
                operation: op()?,
                input: SetProfile { character, profile },
            }
            .into()
        }
        "character.delete" => {
            exact_or_subset(input, &["characterId"], &[])?;
            let character = match input.get("characterId") {
                Some(Value::Str(s)) => {
                    CharacterId::parse(s).map_err(|_| invalid("characterId is not valid"))?
                }
                _ => return Err(invalid("characterId must be a string")),
            };
            IdentityCommand::Delete {
                at,
                resource,
                operation: op()?,
                input: DeleteCharacter { character },
            }
            .into()
        }
        "data.get" => {
            exact_or_subset(input, &[], &["characterId", "namespace", "keys", "cursor"])?;
            let character = match input.get("characterId") {
                None => None,
                Some(Value::Str(s)) => {
                    Some(CharacterId::parse(s).map_err(|_| invalid("characterId is not valid"))?)
                }
                _ => return Err(invalid("characterId must be a string")),
            };
            let namespace = match input.get("namespace") {
                None => resource.clone(),
                Some(Value::Str(s)) => {
                    Namespace::parse(s).map_err(|_| invalid("namespace is not valid"))?
                }
                _ => return Err(invalid("namespace must be a string")),
            };
            let keys = match input.get("keys") {
                None => None,
                Some(Value::Arr(items)) => {
                    if items.len() > PAGE {
                        return Err(invalid("keys holds at most 16 entries"));
                    }
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        let Value::Str(s) = item else {
                            return Err(invalid("keys entries must be strings"));
                        };
                        out.push(DataKey::parse(s).map_err(|_| invalid("invalid data key"))?);
                    }
                    Some(out)
                }
                _ => return Err(invalid("keys must be an array of strings")),
            };
            let cursor = match input.get("cursor") {
                None => None,
                Some(Value::Str(s)) if !s.is_empty() && s.len() <= 96 => Some(s.clone()),
                _ => return Err(invalid("cursor must be a short string")),
            };
            IdentityCommand::DataGet {
                at,
                character,
                any: has("data.read_any"),
                namespace,
                keys,
                cursor,
            }
            .into()
        }
        "data.set" => {
            exact_or_subset(
                input,
                &["key", "value", "expectedVersion"],
                &["characterId"],
            )?;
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
            let character = match input.get("characterId") {
                None => None,
                Some(Value::Str(s)) => {
                    Some(CharacterId::parse(s).map_err(|_| invalid("characterId is not valid"))?)
                }
                _ => return Err(invalid("characterId must be a string")),
            };
            IdentityCommand::DataSet {
                at,
                resource,
                operation: op()?,
                character,
                any: has("data.write_any"),
                key,
                value,
                expected,
            }
            .into()
        }
        "session.save" => {
            exact_or_subset(input, &[], &["position", "bucket", "health", "armour"])?;
            let placement = match input.get("position") {
                None => None,
                Some(Value::Obj(p)) => {
                    exact_or_subset(p, &["x", "y", "z", "heading"], &[])?;
                    let coord = |k: &str| match p.get(k) {
                        Some(Value::Str(s)) => Centimetres::parse(s)
                            .map_err(|_| invalid("position coordinate is not valid")),
                        _ => Err(invalid("position coordinates must be decimal strings")),
                    };
                    let heading = match p.get("heading") {
                        Some(Value::Str(s)) => {
                            Heading::parse(s).map_err(|_| invalid("heading must be 0 to 360"))?
                        }
                        _ => return Err(invalid("heading must be a decimal string")),
                    };
                    Some(Placement {
                        position: Position {
                            x: coord("x")?,
                            y: coord("y")?,
                            z: coord("z")?,
                        },
                        heading,
                    })
                }
                _ => return Err(invalid("position must be an object")),
            };
            let bucket = match input.get("bucket") {
                None => None,
                Some(Value::Int(n)) => {
                    Some(Bucket::new(*n).map_err(|_| invalid("bucket is out of range"))?)
                }
                _ => return Err(invalid("bucket must be an integer")),
            };
            let health = match input.get("health") {
                None => None,
                Some(Value::Int(n)) => Some(
                    fsx_domain::session::health(*n)
                        .map_err(|_| invalid("health must be 0 to 1000"))?,
                ),
                _ => return Err(invalid("health must be an integer")),
            };
            let armour = match input.get("armour") {
                None => None,
                Some(Value::Int(n)) => Some(
                    fsx_domain::session::armour(*n)
                        .map_err(|_| invalid("armour must be 0 to 1000"))?,
                ),
                _ => return Err(invalid("armour must be an integer")),
            };
            if placement.is_none() && bucket.is_none() && health.is_none() && armour.is_none() {
                return Err(invalid("session.save needs at least one field"));
            }
            let save = SaveSession {
                placement,
                bucket,
                health,
                armour,
            };
            IdentityCommand::SessionSave { at, input: save }.into()
        }
        "session.setState" => {
            exact_or_subset(input, &[], &["dead", "lastStand"])?;
            let dead = match input.get("dead") {
                None => None,
                Some(Value::Bool(b)) => Some(*b),
                _ => return Err(invalid("dead must be a boolean")),
            };
            let last_stand = match input.get("lastStand") {
                None => None,
                Some(Value::Bool(b)) => Some(*b),
                _ => return Err(invalid("lastStand must be a boolean")),
            };
            if dead.is_none() && last_stand.is_none() {
                return Err(invalid("session.setState needs dead or lastStand"));
            }
            let state = SetSessionState { dead, last_stand };
            IdentityCommand::SessionSetState {
                at,
                resource,
                operation: op()?,
                input: state,
            }
            .into()
        }
        "moderation.ban" => {
            exact_or_subset(input, &["target", "reason", "durationMinutes"], &[])?;
            let Value::Obj(t) = input.get("target").unwrap() else {
                return Err(invalid("target must be an object"));
            };
            let ban_target = match (t.get("characterId"), t.get("accountId"), t.keys().count()) {
                (Some(Value::Str(c)), None, 1) => BanTarget::Character(
                    CharacterId::parse(c).map_err(|_| invalid("characterId is not valid"))?,
                ),
                (None, Some(Value::Str(a)), 1) => BanTarget::Account(
                    AccountId::parse(a).map_err(|_| invalid("accountId is not valid"))?,
                ),
                _ => {
                    return Err(invalid(
                        "target needs exactly one of characterId or accountId",
                    ));
                }
            };
            let reason = match input.get("reason") {
                Some(Value::Str(s)) => {
                    BanReason::parse(s).map_err(|_| invalid("reason is not valid"))?
                }
                _ => return Err(invalid("reason must be a string")),
            };
            let duration = match input.get("durationMinutes") {
                Some(Value::Int(n)) => BanDuration::new(*n)
                    .map_err(|_| invalid("durationMinutes must be 0 to 525600"))?,
                _ => return Err(invalid("durationMinutes must be an integer")),
            };
            IdentityCommand::Ban {
                at,
                resource,
                operation: op()?,
                input: Ban {
                    target: ban_target,
                    reason,
                    duration,
                },
            }
            .into()
        }
        "moderation.unban" => {
            exact_or_subset(input, &["banId", "reason"], &[])?;
            let ban = match input.get("banId") {
                Some(Value::Str(s)) => {
                    BanId::parse(s).map_err(|_| invalid("banId is not valid"))?
                }
                _ => return Err(invalid("banId must be a string")),
            };
            let reason = match input.get("reason") {
                Some(Value::Str(s)) => {
                    BanReason::parse(s).map_err(|_| invalid("reason is not valid"))?
                }
                _ => return Err(invalid("reason must be a string")),
            };
            IdentityCommand::Unban {
                at,
                resource,
                operation: op()?,
                input: Unban { ban, reason },
            }
            .into()
        }
        "moderation.bans" => {
            exact_or_subset(input, &[], &["cursor", "active"])?;
            let filter = match input.get("active") {
                None => BanFilter::All,
                Some(Value::Bool(true)) => BanFilter::Active,
                Some(Value::Bool(false)) => BanFilter::Inactive,
                _ => return Err(invalid("active must be a boolean")),
            };
            let cursor = match input.get("cursor") {
                None => None,
                Some(Value::Str(s)) if !s.is_empty() && s.len() <= 96 => Some(s.clone()),
                _ => return Err(invalid("cursor must be a short string")),
            };
            IdentityCommand::Bans { at, filter, cursor }.into()
        }
        _ => {
            return Err(Refusal::new(ErrorCode::Unsupported, "unknown method"));
        }
    })
}

pub fn resource_command(method: &str, input: &Object) -> Result<Command, Refusal> {
    match method {
        "character.lookup" => {
            let query = match (
                input.get("kind"),
                input.get("value"),
                input.get("characterId"),
                input.keys().count(),
            ) {
                (Some(Value::Str(k)), Some(Value::Str(v)), None, 2) => Lookup::Number {
                    kind: NumberKind::parse(k).map_err(|_| invalid("invalid number kind"))?,
                    value: PublicNumber::parse(v).map_err(|_| invalid("invalid public number"))?,
                },
                (None, None, Some(Value::Str(c)), 1) => Lookup::Character(
                    CharacterId::parse(c).map_err(|_| invalid("invalid characterId"))?,
                ),
                _ => {
                    return Err(invalid(
                        "character.lookup takes either {kind, value} or {characterId}",
                    ));
                }
            };
            Ok(IdentityCommand::Lookup { query }.into())
        }
        "moderation.check" => {
            exact_or_subset(input, &["identifiers"], &["tokens"])?;
            let Value::Arr(items) = input.get("identifiers").unwrap() else {
                return Err(invalid("identifiers must be an array"));
            };
            if items.len() > MAX_IDENTIFIERS {
                return Err(invalid("too many identifiers"));
            }
            let mut identifiers = Vec::with_capacity(items.len());
            for item in items {
                let Value::Str(s) = item else {
                    return Err(invalid("identifiers must be strings"));
                };
                if let Ok(id) = StaffIdentifier::parse(s) {
                    identifiers.push(id);
                }
            }
            Ok(IdentityCommand::Check {
                identifiers,
                tokens: crate::identity_admin::tokens(input.get("tokens"))?,
            }
            .into())
        }
        _ => Err(invalid("this method needs sessionId and generation")),
    }
}

/// Namespace filter for `data.get`: a resource may always read its own
/// namespace, and others only if listed in `resources.<name>.data_read`.
pub fn allowed(command: &Command, resource: Option<&Resource>) -> Result<(), Refusal> {
    let Command::Identity(c) = command else {
        return Ok(());
    };
    if let IdentityCommand::DataGet { namespace, .. } = c.as_ref() {
        let Some(res) = resource else {
            return Err(Refusal::new(
                ErrorCode::Forbidden,
                "resource is not configured",
            ));
        };
        if !res.data_read.contains(namespace.as_str()) {
            // Own namespace check is done via caller name in link_frames.
            return Err(Refusal::new(
                ErrorCode::Forbidden,
                "resource may not read that data namespace",
            ));
        }
    }
    Ok(())
}

/// Namespace filter including the caller's own namespace.
pub fn allowed_for(
    command: &Command,
    caller: &ResourceName,
    resource: Option<&Resource>,
) -> Result<(), Refusal> {
    let Command::Identity(c) = command else {
        return Ok(());
    };
    if let IdentityCommand::DataGet { namespace, .. } = c.as_ref()
        && namespace != caller
    {
        return allowed(command, resource);
    }
    Ok(())
}

/// `fsx-server bans list | add | remove`.
pub fn bans_cli(args: &[String]) -> Result<serde_json::Value, Failure> {
    match args.first().map(String::as_str) {
        Some("list") => {
            let (cfg, flags) = load(&args[1..], &["--active"])?;
            let (_lock, conn) = crate::open_owned(&cfg, fsx_storage::Access::ReadOnly)?;
            fsx_storage::identify(&conn, &cfg.world)?;
            let filter = if flags.iter().any(|f| f == "--active") {
                BanFilter::Active
            } else {
                BanFilter::All
            };
            let list = moderation::list_bans(&conn, filter, 100, unix_now_ms())?;
            Ok(json!({
                "ok": true,
                "world": cfg.world.as_str(),
                "count": list.len(),
                "bans": list.iter().map(ban_json).collect::<Vec<_>>(),
            }))
        }
        Some("add") => {
            let (cfg, flags) = load(
                &args[1..],
                &[
                    "--character",
                    "--account",
                    "--reason",
                    "--duration",
                    "--operator",
                ],
            )?;
            let target = moderation::parse_ban_target(
                flag(&flags, "--character"),
                flag(&flags, "--account"),
            )?;
            let reason = BanReason::parse(
                flag(&flags, "--reason")
                    .ok_or_else(|| Failure::Usage(format!("--reason is required\n{USAGE}")))?,
            )
            .map_err(|e| Failure::Usage(e.to_string()))?;
            let minutes: u32 = flag(&flags, "--duration")
                .unwrap_or("0")
                .parse()
                .map_err(|_| Failure::Usage("duration must be minutes from 0 to 525600".into()))?;
            let duration = BanDuration::new(minutes).map_err(|e| Failure::Usage(e.to_string()))?;
            let op = operator(&flags)?;
            let (_lock, mut conn) = crate::open_owned(&cfg, fsx_storage::Access::ReadWrite)?;
            fsx_storage::identify(&conn, &cfg.world)?;
            let ban_id = BanId::from_bits(fsx_core::executor::Ids::ban_bits(
                &mut crate::ids::RandomIds,
            ));
            let view = moderation::add_ban(
                &mut conn,
                &target,
                &reason,
                duration,
                &ban_id,
                &op,
                unix_now_ms(),
            )?;
            Ok(json!({"ok": true, "world": cfg.world.as_str(), "ban": ban_json(&view)}))
        }
        Some("remove") => {
            let (cfg, flags) = load(&args[1..], &["--ban", "--reason", "--operator"])?;
            let ban_id = BanId::parse(
                flag(&flags, "--ban")
                    .ok_or_else(|| Failure::Usage(format!("--ban is required\n{USAGE}")))?,
            )
            .map_err(|e| Failure::Usage(e.to_string()))?;
            let reason = BanReason::parse(
                flag(&flags, "--reason")
                    .ok_or_else(|| Failure::Usage(format!("--reason is required\n{USAGE}")))?,
            )
            .map_err(|e| Failure::Usage(e.to_string()))?;
            let op = operator(&flags)?;
            let (_lock, mut conn) = crate::open_owned(&cfg, fsx_storage::Access::ReadWrite)?;
            fsx_storage::identify(&conn, &cfg.world)?;
            let view = moderation::remove_ban(&mut conn, &ban_id, &reason, &op, unix_now_ms())?;
            Ok(json!({"ok": true, "world": cfg.world.as_str(), "ban": ban_json(&view)}))
        }
        _ => Err(Failure::Usage(format!(
            "bans needs a subcommand: list, add or remove\n{USAGE}"
        ))),
    }
}

fn ban_json(b: &fsx_core::identity::BanView) -> serde_json::Value {
    json!({
        "banId": b.ban.as_str(),
        "accountId": b.account.as_str(),
        "reason": b.reason,
        "createdAt": b.created_at_ms.to_string(),
        "until": b.until_ms.map(|t| t.to_string()),
        "active": b.active,
        "revokedAt": b.revoked_at_ms.map(|t| t.to_string()),
    })
}

/// `fsx-server characters restore`.
pub fn restore_cli(cfg: &Config, flags: &[String]) -> Result<serde_json::Value, Failure> {
    let character = CharacterId::parse(
        flag(flags, "--character")
            .ok_or_else(|| Failure::Usage(format!("--character is required\n{USAGE}")))?,
    )
    .map_err(|e| Failure::Usage(e.to_string()))?;
    let op = operator(flags)?;
    let (_lock, mut conn) = crate::open_owned(cfg, fsx_storage::Access::ReadWrite)?;
    fsx_storage::identify(&conn, &cfg.world)?;
    let restored = fsx_storage::identity_ext::restore_character(
        &mut conn,
        &character,
        cfg.identity.settings.character_slots,
        &op,
        unix_now_ms() / 1000,
    )?;
    Ok(json!({
        "ok": true,
        "world": cfg.world.as_str(),
        "characterId": restored.character.as_str(),
        "slot": restored.slot,
    }))
}
