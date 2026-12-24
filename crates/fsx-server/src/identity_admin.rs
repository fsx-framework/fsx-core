// SPDX-License-Identifier: GPL-3.0-only
//! Server config, wire parsing, policy checks and operator CLI for
//! licences, anti-cheat bans, token matching, character admin and account
//! data.
//!
//! A licence change takes either frame shape: with a session it is the
//! actor's (grant `licenses.issue`; the core checks the actor's issuer
//! standing), without one the resource's, which also needs
//! `licenses.manage`. Every licence a call names must be configured; the
//! issuers and the expiry come from `[licenses.<id>]`, never from input.

use crate::calls::invalid;
use crate::config::{ConfigError, Resource};
use crate::identity_ext::{canonical_json, exact_or_subset};
use crate::{Failure, USAGE, flag, load, operator, unix_now_ms};
use fsx_core::executor::{AdminCommand, At, Command};
use fsx_core::outcome::Refusal;
use fsx_domain::admin::{
    AnyTarget, BanAny, ChangeLicense, Evidence, ForceDelete, LicenseAction, LicenseId,
    MAX_EXPIRY_DAYS, MAX_LICENSES, MAX_TOKENS, Rename, SetSlots, Slots, TokenHash,
};
use fsx_domain::data::{DataKey, DataValue, DataVersion, Namespace, PAGE, SetAccountData};
use fsx_domain::groups::{Grade, GroupId, Label, StaffReason};
use fsx_domain::identity::DisplayName;
use fsx_domain::moderation::{BanDuration, BanReason};
use fsx_domain::profile::{Lookup, NamePart, NumberKind, PublicNumber};
use fsx_protocol::{Object, Value};
use fsx_types::{AccountId, CharacterId, ErrorCode, OperationId, ResourceName, SessionId};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;

/// `[licenses.<id>]`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawLicense {
    pub label: String,
    #[serde(default)]
    pub expiry_days: Option<u32>,
    #[serde(default)]
    pub issuer_groups: Vec<String>,
    #[serde(default)]
    pub issuer_min_grade: Option<i64>,
}

/// `[moderation]`.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawModeration {
    #[serde(default)]
    pub token_match: Option<bool>,
}

/// One validated licence.
#[derive(Clone, Debug, Serialize)]
pub struct LicenseConfig {
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiry_days: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub issuer_groups: Vec<String>,
    pub issuer_min_grade: u8,
}

/// Effective licences and moderation settings; left out of the digest
/// input at their defaults, so earlier configurations keep theirs.
#[derive(Clone, Debug, Serialize)]
pub struct AdminConfig {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub licenses: BTreeMap<String, LicenseConfig>,
    pub token_match: bool,
}

impl Default for AdminConfig {
    fn default() -> AdminConfig {
        AdminConfig {
            licenses: BTreeMap::new(),
            token_match: true,
        }
    }
}

impl AdminConfig {
    pub fn is_default(&self) -> bool {
        self.licenses.is_empty() && self.token_match
    }

    /// What the storage applies.
    pub fn settings(&self) -> fsx_storage::identity_admin::Settings {
        fsx_storage::identity_admin::Settings {
            licenses: self
                .licenses
                .iter()
                .filter_map(|(id, l)| Some((LicenseId::parse(id).ok()?, l.label.clone())))
                .collect(),
            token_match: self.token_match,
        }
    }
}

/// Validate `[licenses.<id>]` and `[moderation]`: issuer groups must be
/// configured groups (with the groups module).
pub fn config(
    raw: BTreeMap<String, RawLicense>,
    moderation: Option<RawModeration>,
    groups: &BTreeMap<String, crate::config::Group>,
) -> Result<AdminConfig, ConfigError> {
    if raw.len() > MAX_LICENSES {
        return Err(ConfigError(format!(
            "licenses: at most {MAX_LICENSES} licences are allowed"
        )));
    }
    let mut licenses = BTreeMap::new();
    for (id, l) in raw {
        let at = |what: &str| format!("licenses.{id:.32}.{what}");
        LicenseId::parse(&id).map_err(|e| ConfigError(format!("licenses.{id:.32}: {e}")))?;
        Label::parse(&l.label).map_err(|e| ConfigError(format!("{}: {e}", at("label"))))?;
        if l.expiry_days.is_some_and(|d| d == 0 || d > MAX_EXPIRY_DAYS) {
            return Err(ConfigError(format!(
                "{}: from 1 to {MAX_EXPIRY_DAYS} days",
                at("expiry_days")
            )));
        }
        let min = l.issuer_min_grade.unwrap_or(0);
        let min = u8::try_from(min).map_err(|_| {
            ConfigError(format!(
                "{}: grades are from 0 to 255",
                at("issuer_min_grade")
            ))
        })?;
        let mut issuers = Vec::with_capacity(l.issuer_groups.len());
        for g in l.issuer_groups {
            if !groups.contains_key(&g) {
                return Err(ConfigError(format!(
                    "{}: {g:.64} is not a configured group",
                    at("issuer_groups")
                )));
            }
            if issuers.contains(&g) {
                return Err(ConfigError(format!(
                    "{}: {g:.64} is listed twice",
                    at("issuer_groups")
                )));
            }
            issuers.push(g);
        }
        licenses.insert(
            id,
            LicenseConfig {
                label: l.label,
                expiry_days: l.expiry_days,
                issuer_groups: issuers,
                issuer_min_grade: min,
            },
        );
    }
    Ok(AdminConfig {
        licenses,
        token_match: moderation.and_then(|m| m.token_match).unwrap_or(true),
    })
}

/// The methods built here.
pub const METHODS: &[&str] = &[
    "licenses.issue",
    "licenses.suspend",
    "licenses.revoke",
    "licenses.list",
    "licenses.check",
    "moderation.banAny",
    "character.rename",
    "character.forceDelete",
    "character.setSlots",
    "data.getAccount",
    "data.setAccount",
];

fn character(input: &Object, key: &str) -> Result<CharacterId, Refusal> {
    match input.get(key) {
        Some(Value::Str(s)) => {
            CharacterId::parse(s).map_err(|_| invalid("characterId is not valid"))
        }
        _ => Err(invalid("characterId must be a string")),
    }
}

fn reason(input: &Object) -> Result<StaffReason, Refusal> {
    match input.get("reason") {
        Some(Value::Str(s)) => {
            StaffReason::parse(s).map_err(|_| invalid("reason is 1 to 48 of a-z 0-9 . _ -"))
        }
        _ => Err(invalid("reason must be a string")),
    }
}

fn license(v: Option<&Value>) -> Result<LicenseId, Refusal> {
    match v {
        Some(Value::Str(s)) => LicenseId::parse(s).map_err(|_| invalid("licenseId is not valid")),
        _ => Err(invalid("licenseId must be a string")),
    }
}

fn string<'a>(input: &'a Object, key: &str, message: &'static str) -> Result<&'a str, Refusal> {
    match input.get(key) {
        Some(Value::Str(s)) => Ok(s),
        _ => Err(invalid(message)),
    }
}

/// The hardware token digests of `moderation.check` and the bind frame:
/// at most 16 SHA-256 digests.
pub fn tokens(v: Option<&Value>) -> Result<Vec<TokenHash>, Refusal> {
    match v {
        None => Ok(Vec::new()),
        Some(Value::Arr(items)) if items.len() <= MAX_TOKENS => items
            .iter()
            .map(|t| match t {
                Value::Str(s) => {
                    TokenHash::parse(s).map_err(|_| invalid("tokens are SHA-256 digests"))
                }
                _ => Err(invalid("tokens are SHA-256 digests")),
            })
            .collect(),
        _ => Err(invalid("tokens is an array of at most 16 digests")),
    }
}

fn lookup(input: &Object) -> Result<Lookup, Refusal> {
    match (
        input.get("kind"),
        input.get("value"),
        input.get("characterId"),
    ) {
        (Some(Value::Str(k)), Some(Value::Str(v)), None) => Ok(Lookup::Number {
            kind: NumberKind::parse(k).map_err(|_| invalid("invalid number kind"))?,
            value: PublicNumber::parse(v).map_err(|_| invalid("invalid public number"))?,
        }),
        (None, None, Some(_)) => Ok(Lookup::Character(character(input, "characterId")?)),
        _ => Err(invalid(
            "licenses.check takes either {kind, value} or {characterId}",
        )),
    }
}

/// Build the executor command of an method; `at` is the session, when the
/// frame carries one. The configuration fills in a licence's issuers and
/// expiry at [`resolve`].
pub fn command(
    method: &str,
    at: Option<At>,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    let op = move || operation.ok_or_else(|| invalid("operationId is required"));
    let session =
        |at: Option<At>| at.ok_or_else(|| invalid("this method needs sessionId and generation"));
    let resource_level = |at: &Option<At>| {
        if at.is_some() {
            Err(invalid("this method takes no sessionId or generation"))
        } else {
            Ok(())
        }
    };
    Ok(match method {
        "licenses.issue" | "licenses.suspend" | "licenses.revoke" => {
            let action = match method {
                "licenses.issue" => {
                    exact_or_subset(input, &["characterId", "licenseId", "reason"], &[])?;
                    LicenseAction::Issue { expiry_days: None }
                }
                "licenses.revoke" => {
                    exact_or_subset(input, &["characterId", "licenseId", "reason"], &[])?;
                    LicenseAction::Revoke
                }
                _ => {
                    exact_or_subset(input, &["characterId", "licenseId", "until", "reason"], &[])?;
                    let until = string(
                        input,
                        "until",
                        "until must be a decimal string of Unix milliseconds",
                    )?;
                    let n = fsx_types::num::parse_decimal("until", until, i64::MAX as u64)
                        .map_err(|_| {
                            invalid("until must be a decimal string of Unix milliseconds")
                        })?;
                    LicenseAction::Suspend {
                        until_ms: i64::try_from(n).map_err(|_| invalid("until is out of range"))?,
                    }
                }
            };
            AdminCommand::License {
                at,
                resource,
                operation: op()?,
                input: ChangeLicense {
                    character: character(input, "characterId")?,
                    license: license(input.get("licenseId"))?,
                    action,
                    reason: reason(input)?,
                },
                issuers: Vec::new(),
                min_grade: Grade::new(0).map_err(|_| invalid("grade"))?,
            }
            .into()
        }
        "licenses.list" => {
            resource_level(&at)?;
            exact_or_subset(input, &["characterId"], &[])?;
            AdminCommand::Licenses {
                character: character(input, "characterId")?,
            }
            .into()
        }
        "licenses.check" => {
            resource_level(&at)?;
            exact_or_subset(input, &[], &["kind", "value", "characterId", "licenseId"])?;
            AdminCommand::Check {
                query: lookup(input)?,
                license: input
                    .get("licenseId")
                    .map(|v| license(Some(v)))
                    .transpose()?,
            }
            .into()
        }
        "moderation.banAny" => {
            resource_level(&at)?;
            exact_or_subset(
                input,
                &["target", "reason", "durationMinutes", "evidence"],
                &[],
            )?;
            let Some(Value::Obj(t)) = input.get("target") else {
                return Err(invalid("target must be an object"));
            };
            let one = |key: &str| match (t.get(key), t.keys().count()) {
                (Some(Value::Str(s)), 1) => Some(s.as_str()),
                _ => None,
            };
            let target = if let Some(c) = one("characterId") {
                AnyTarget::Character(
                    CharacterId::parse(c).map_err(|_| invalid("characterId is not valid"))?,
                )
            } else if let Some(a) = one("accountId") {
                AnyTarget::Account(
                    AccountId::parse(a).map_err(|_| invalid("accountId is not valid"))?,
                )
            } else if let Some(s) = one("sessionId") {
                AnyTarget::Session(
                    SessionId::parse(s).map_err(|_| invalid("sessionId is not valid"))?,
                )
            } else {
                return Err(invalid(
                    "target needs exactly one of characterId, accountId or sessionId",
                ));
            };
            let duration = match input.get("durationMinutes") {
                Some(Value::Int(n)) => BanDuration::new(*n)
                    .map_err(|_| invalid("durationMinutes must be 0 to 525600"))?,
                _ => return Err(invalid("durationMinutes must be an integer")),
            };
            AdminCommand::BanAny {
                resource,
                operation: op()?,
                input: BanAny {
                    target,
                    reason: BanReason::parse(string(input, "reason", "reason must be a string")?)
                        .map_err(|_| invalid("reason is not valid"))?,
                    duration,
                    evidence: Evidence::parse(string(
                        input,
                        "evidence",
                        "evidence must be a string",
                    )?)
                    .map_err(|_| invalid("evidence must be 1 to 512 characters"))?,
                },
            }
            .into()
        }
        "character.rename" => {
            resource_level(&at)?;
            exact_or_subset(
                input,
                &["characterId", "displayName", "reason"],
                &["firstName", "lastName"],
            )?;
            let names = match (input.get("firstName"), input.get("lastName")) {
                (None, None) => None,
                (Some(Value::Str(f)), Some(Value::Str(l))) => Some((
                    NamePart::parse(f).map_err(|_| invalid("firstName is not valid"))?,
                    NamePart::parse(l).map_err(|_| invalid("lastName is not valid"))?,
                )),
                _ => {
                    return Err(invalid(
                        "firstName and lastName are given together, as strings",
                    ));
                }
            };
            AdminCommand::Rename {
                resource,
                operation: op()?,
                input: Rename {
                    character: character(input, "characterId")?,
                    display_name: DisplayName::parse(string(
                        input,
                        "displayName",
                        "displayName must be a string",
                    )?)
                    .map_err(|_| invalid("displayName is not valid"))?,
                    names,
                    reason: reason(input)?,
                },
            }
            .into()
        }
        "character.forceDelete" => {
            resource_level(&at)?;
            exact_or_subset(input, &["characterId", "reason"], &[])?;
            AdminCommand::ForceDelete {
                resource,
                operation: op()?,
                input: ForceDelete {
                    character: character(input, "characterId")?,
                    reason: reason(input)?,
                },
            }
            .into()
        }
        "character.setSlots" => {
            resource_level(&at)?;
            exact_or_subset(input, &["characterId", "slots", "reason"], &[])?;
            let slots = match input.get("slots") {
                Some(Value::Int(n)) => {
                    Slots::new(*n).map_err(|_| invalid("slots must be from 1 to 16"))?
                }
                _ => return Err(invalid("slots must be an integer")),
            };
            AdminCommand::SetSlots {
                resource,
                operation: op()?,
                input: SetSlots {
                    character: character(input, "characterId")?,
                    slots,
                    reason: reason(input)?,
                },
            }
            .into()
        }
        "data.getAccount" => {
            let at = session(at)?;
            exact_or_subset(input, &[], &["namespace", "keys", "cursor"])?;
            let namespace = match input.get("namespace") {
                None => resource.clone(),
                Some(Value::Str(s)) => {
                    Namespace::parse(s).map_err(|_| invalid("namespace is not valid"))?
                }
                _ => return Err(invalid("namespace must be a string")),
            };
            let keys = match input.get("keys") {
                None => None,
                Some(Value::Arr(items)) if items.len() <= PAGE => Some(
                    items
                        .iter()
                        .map(|i| match i {
                            Value::Str(s) => {
                                DataKey::parse(s).map_err(|_| invalid("invalid data key"))
                            }
                            _ => Err(invalid("keys entries must be strings")),
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                ),
                _ => return Err(invalid("keys must be an array of at most 16 keys")),
            };
            let cursor = match input.get("cursor") {
                None => None,
                Some(Value::Str(s)) if !s.is_empty() && s.len() <= 96 => Some(s.clone()),
                _ => return Err(invalid("cursor must be a short string")),
            };
            AdminCommand::DataGet {
                at,
                namespace,
                keys,
                cursor,
            }
            .into()
        }
        "data.setAccount" => {
            let at = session(at)?;
            exact_or_subset(input, &["key", "value", "expectedVersion"], &[])?;
            let key = DataKey::parse(string(input, "key", "key must be a string")?)
                .map_err(|_| invalid("invalid data key"))?;
            let value = match input.get("value") {
                Some(Value::Null) => None,
                Some(v @ (Value::Obj(_) | Value::Arr(_))) => Some(
                    DataValue::from_canonical(&canonical_json(v))
                        .map_err(|_| invalid("value must be a JSON object or array up to 8 KiB"))?,
                ),
                _ => return Err(invalid("value must be a JSON object, array, or null")),
            };
            let expected = DataVersion::parse(string(
                input,
                "expectedVersion",
                "expectedVersion must be a decimal string",
            )?)
            .map_err(|_| invalid("expectedVersion must be a canonical decimal string"))?;
            AdminCommand::DataSet {
                at,
                operation: op()?,
                input: SetAccountData {
                    namespace: resource.clone(),
                    key,
                    value,
                    expected,
                },
                resource,
            }
            .into()
        }
        _ => return Err(Refusal::new(ErrorCode::Unsupported, "unknown method")),
    })
}

/// The configuration and policy beyond grants: a licence must be
/// configured (its issuers and expiry come from it); a resource-level
/// licence change also needs `licenses.manage`; `data.getAccount` of
/// another namespace needs it in `data_read`.
pub fn resolve(
    command: Command,
    caller: &ResourceName,
    resource: Option<&Resource>,
    cfg: &crate::config::Config,
) -> Result<Command, Refusal> {
    let Command::Admin(mut c) = command else {
        return Ok(command);
    };
    let unknown = || invalid("licenseId is not a configured licence");
    match c.as_mut() {
        AdminCommand::License {
            at,
            input,
            issuers,
            min_grade,
            ..
        } => {
            let def = cfg
                .admin
                .licenses
                .get(input.license.as_str())
                .ok_or_else(unknown)?;
            if at.is_none() && !resource.is_some_and(|r| r.grants.contains("licenses.manage")) {
                return Err(Refusal::new(
                    ErrorCode::Forbidden,
                    "a resource-level licence change needs licenses.manage",
                ));
            }
            if let LicenseAction::Issue { expiry_days } = &mut input.action {
                *expiry_days = def.expiry_days;
            }
            *issuers = def
                .issuer_groups
                .iter()
                .filter_map(|g| GroupId::parse(g).ok())
                .collect();
            *min_grade = Grade::new(u32::from(def.issuer_min_grade)).map_err(|_| unknown())?;
        }
        AdminCommand::Check {
            license: Some(id), ..
        } if !cfg.admin.licenses.contains_key(id.as_str()) => return Err(unknown()),
        AdminCommand::DataGet { namespace, .. }
            if namespace != caller
                && !resource.is_some_and(|r| r.data_read.contains(namespace.as_str())) =>
        {
            return Err(Refusal::new(
                ErrorCode::Forbidden,
                "resource may not read that data namespace",
            ));
        }
        _ => {}
    }
    Ok(Command::Admin(c))
}

/// `fsx-server characters rename | delete` (core stopped).
pub fn characters_cli(sub: &str, args: &[String]) -> Result<serde_json::Value, Failure> {
    let need = |flags: &[String], name: &str| -> Result<String, Failure> {
        flag(flags, name)
            .map(str::to_owned)
            .ok_or_else(|| Failure::Usage(format!("{name} is required\n{USAGE}")))
    };
    let usage = |e: &dyn std::fmt::Display| Failure::Usage(e.to_string());
    match sub {
        "rename" => {
            let (cfg, flags) = load(
                args,
                &[
                    "--character",
                    "--name",
                    "--first",
                    "--last",
                    "--reason",
                    "--operator",
                ],
            )?;
            let names = match (flag(&flags, "--first"), flag(&flags, "--last")) {
                (None, None) => None,
                (Some(f), Some(l)) => Some((
                    NamePart::parse(f).map_err(|e| usage(&e))?,
                    NamePart::parse(l).map_err(|e| usage(&e))?,
                )),
                _ => return Err(Failure::Usage("give --first and --last together".into())),
            };
            let input = Rename {
                character: CharacterId::parse(&need(&flags, "--character")?)
                    .map_err(|e| usage(&e))?,
                display_name: DisplayName::parse(&need(&flags, "--name")?)
                    .map_err(|e| usage(&e))?,
                names,
                reason: StaffReason::parse(&need(&flags, "--reason")?).map_err(|e| usage(&e))?,
            };
            let op = operator(&flags)?;
            let (_lock, mut conn) = crate::open_owned(&cfg, fsx_storage::Access::ReadWrite)?;
            fsx_storage::identify(&conn, &cfg.world)?;
            fsx_storage::identity_admin::admin::rename_offline(
                &mut conn,
                &input,
                &op,
                unix_now_ms(),
            )?;
            Ok(json!({
                "ok": true,
                "world": cfg.world.as_str(),
                "characterId": input.character.as_str(),
                "displayName": input.display_name.as_str(),
            }))
        }
        "delete" => {
            let (cfg, flags) = load(args, &["--character", "--force", "--reason", "--operator"])?;
            if !flags.iter().any(|f| f == "--force") {
                return Err(Failure::Usage(format!(
                    "characters delete hides a character for good (its ledgers stay); pass --force\n{USAGE}"
                )));
            }
            let character =
                CharacterId::parse(&need(&flags, "--character")?).map_err(|e| usage(&e))?;
            let reason = StaffReason::parse(&need(&flags, "--reason")?).map_err(|e| usage(&e))?;
            let op = operator(&flags)?;
            let (_lock, mut conn) = crate::open_owned(&cfg, fsx_storage::Access::ReadWrite)?;
            fsx_storage::identify(&conn, &cfg.world)?;
            fsx_storage::identity_admin::admin::hide_offline(
                &mut conn,
                &character,
                &reason,
                &op,
                unix_now_ms(),
            )?;
            Ok(json!({
                "ok": true,
                "world": cfg.world.as_str(),
                "characterId": character.as_str(),
                "hidden": true,
            }))
        }
        _ => Err(Failure::Usage(format!(
            "characters needs a subcommand: list, restore, rename or delete\n{USAGE}"
        ))),
    }
}

/// `fsx-server accounts slots` (core stopped).
pub fn accounts_cli(args: &[String]) -> Result<serde_json::Value, Failure> {
    match args.first().map(String::as_str) {
        Some("slots") => {
            let (cfg, flags) = load(
                &args[1..],
                &["--account", "--slots", "--reason", "--operator"],
            )?;
            let usage = |m: String| Failure::Usage(format!("{m}\n{USAGE}"));
            let account = AccountId::parse(
                flag(&flags, "--account").ok_or_else(|| usage("--account is required".into()))?,
            )
            .map_err(|e| usage(e.to_string()))?;
            let slots = flag(&flags, "--slots")
                .and_then(|s| s.parse::<u32>().ok())
                .and_then(|n| Slots::new(n).ok())
                .ok_or_else(|| usage("--slots must be from 1 to 16".into()))?;
            let reason = StaffReason::parse(
                flag(&flags, "--reason").ok_or_else(|| usage("--reason is required".into()))?,
            )
            .map_err(|e| usage(e.to_string()))?;
            let op = operator(&flags)?;
            let (_lock, mut conn) = crate::open_owned(&cfg, fsx_storage::Access::ReadWrite)?;
            fsx_storage::identify(&conn, &cfg.world)?;
            let before = fsx_storage::identity_admin::admin::set_slots_offline(
                &mut conn,
                &account,
                slots,
                cfg.identity.settings.character_slots,
                &reason,
                &op,
                unix_now_ms(),
            )?;
            Ok(json!({
                "ok": true,
                "world": cfg.world.as_str(),
                "accountId": account.as_str(),
                "slots": slots.get(),
                "before": before,
            }))
        }
        _ => Err(Failure::Usage(format!(
            "accounts needs a subcommand: slots\n{USAGE}"
        ))),
    }
}
