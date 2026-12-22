// SPDX-License-Identifier: GPL-3.0-only
//! Joint-account money at the server boundary: `[economy.joint_accounts]`,
//! the exact input of the `accounts.*` calls, and `money.setPayroll`.

use crate::config::ConfigError;
use fsx_core::executor::{At, Command, MoneyCommand};
use fsx_core::money::MoneyCall;
use fsx_core::outcome::Refusal;
use fsx_domain::joint::{
    ChangeMember, CreateJoint, JointAccountId, JointLabel, JointMove, JointRole, JointSettings,
    JointTarget, JointTransfer, MAX_MEMBERS, MAX_PER_CHARACTER, MemberAction, SetPayroll,
};
use fsx_domain::money::{Direction, MoneyReason};
use fsx_protocol::{Object, Value};
use fsx_types::{Amount, CharacterId, ErrorCode, OperationId, ResourceName};
use serde::{Deserialize, Serialize};

/// `[economy.joint_accounts]`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawJoint {
    #[serde(default)]
    max_per_character: Option<i64>,
    #[serde(default)]
    max_members: Option<i64>,
}

/// The effective joint account limits; left out of the digest input at
/// their defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct JointConfig {
    pub max_per_character: u32,
    pub max_members: u32,
}

impl Default for JointConfig {
    fn default() -> JointConfig {
        let d = JointSettings::default();
        JointConfig {
            max_per_character: d.max_per_character,
            max_members: d.max_members,
        }
    }
}

impl JointConfig {
    pub fn is_default(&self) -> bool {
        *self == JointConfig::default()
    }

    pub fn settings(&self) -> JointSettings {
        JointSettings {
            max_per_character: self.max_per_character,
            max_members: self.max_members,
        }
    }
}

/// Validate `[economy.joint_accounts]`: memberships per character 1–16
/// (default 2), members per account 2–32 (default 8).
pub fn config(raw: Option<RawJoint>) -> Result<JointConfig, ConfigError> {
    let d = JointConfig::default();
    let Some(raw) = raw else { return Ok(d) };
    let bounded = |v: Option<i64>, lo: u32, hi: u32, default: u32, key: &str| match v {
        None => Ok(default),
        Some(n) => u32::try_from(n)
            .ok()
            .filter(|n| (lo..=hi).contains(n))
            .ok_or_else(|| {
                ConfigError(format!(
                    "economy.joint_accounts.{key} must be from {lo} to {hi}"
                ))
            }),
    };
    Ok(JointConfig {
        max_per_character: bounded(
            raw.max_per_character,
            1,
            MAX_PER_CHARACTER,
            d.max_per_character,
            "max_per_character",
        )?,
        max_members: bounded(
            raw.max_members,
            2,
            MAX_MEMBERS,
            d.max_members,
            "max_members",
        )?,
    })
}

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

fn account(input: &Object, key: &str) -> Result<JointAccountId, Refusal> {
    text(input, key)
        .and_then(|s| JointAccountId::parse(s).ok())
        .ok_or_else(|| invalid("accountId is acc followed by a positive decimal number"))
}

fn character(input: &Object, key: &str) -> Result<CharacterId, Refusal> {
    text(input, key)
        .and_then(|s| CharacterId::parse(s).ok())
        .ok_or_else(|| invalid("a character ID is not valid"))
}

fn amount(input: &Object) -> Result<Amount, Refusal> {
    text(input, "amount")
        .and_then(|s| Amount::parse(s).ok())
        .ok_or_else(|| invalid("amount must be a positive canonical decimal string"))
}

fn reason(input: &Object) -> Result<MoneyReason, Refusal> {
    text(input, "reason")
        .and_then(|s| MoneyReason::parse(s).ok())
        .ok_or_else(|| invalid("reason must be 1-48 characters of a-z 0-9 . _ -"))
}

fn role(input: &Object) -> Result<JointRole, Refusal> {
    text(input, "role")
        .ok_or_else(|| invalid("role must be a string"))
        .and_then(|s| {
            JointRole::parse_given(s).map_err(|e| match e {
                fsx_domain::joint::InputError::Owner => {
                    invalid("the owner role is the creator's and cannot be given")
                }
                _ => invalid("role is manage, withdraw, deposit or view"),
            })
        })
}

fn cursor(input: &Object) -> Result<Option<String>, Refusal> {
    match input.get("cursor") {
        None => Ok(None),
        Some(Value::Str(s)) if !s.is_empty() && s.len() <= 96 => Ok(Some(s.clone())),
        _ => Err(invalid("cursor must be a short string")),
    }
}

/// The executor command of an `accounts.*` call.
pub fn command(
    method: &str,
    at: At,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    let member = |action: MemberAction| -> Result<MoneyCall, Refusal> {
        Ok(MoneyCall::ChangeMember(ChangeMember {
            account: account(input, "accountId")?,
            character: character(input, "characterId")?,
            action,
        }))
    };
    let call = match method {
        "accounts.list" => {
            fields(input, &[], &[])?;
            return Ok(MoneyCommand::JointAccounts { at, account: None }.into());
        }
        "accounts.get" => {
            fields(input, &["accountId"], &["accountId"])?;
            return Ok(MoneyCommand::JointAccounts {
                at,
                account: Some(account(input, "accountId")?),
            }
            .into());
        }
        "accounts.history" => {
            fields(input, &["accountId", "cursor"], &["accountId"])?;
            return Ok(MoneyCommand::JointHistory {
                at,
                account: account(input, "accountId")?,
                cursor: cursor(input)?,
            }
            .into());
        }
        "accounts.create" => {
            fields(input, &["label"], &["label"])?;
            let label = text(input, "label")
                .and_then(|s| JointLabel::parse(s).ok())
                .ok_or_else(|| invalid("label is 1-48 characters without control characters"))?;
            MoneyCall::CreateJoint(CreateJoint { label })
        }
        "accounts.addMember" | "accounts.setRole" => {
            let all = ["accountId", "characterId", "role"];
            fields(input, &all, &all)?;
            let r = role(input)?;
            member(if method == "accounts.addMember" {
                MemberAction::Add(r)
            } else {
                MemberAction::SetRole(r)
            })?
        }
        "accounts.removeMember" => {
            let all = ["accountId", "characterId"];
            fields(input, &all, &all)?;
            member(MemberAction::Remove)?
        }
        "accounts.deposit" | "accounts.withdraw" => {
            let all = ["accountId", "amount"];
            fields(input, &all, &all)?;
            MoneyCall::JointMove(JointMove {
                account: account(input, "accountId")?,
                direction: if method == "accounts.deposit" {
                    Direction::Deposit
                } else {
                    Direction::Withdraw
                },
                amount: amount(input)?,
            })
        }
        "accounts.transfer" => {
            fields(
                input,
                &[
                    "accountId",
                    "toCharacterId",
                    "toAccountId",
                    "toNumber",
                    "amount",
                    "reason",
                ],
                &["accountId", "amount", "reason"],
            )?;
            let to = match (
                input.get("toCharacterId"),
                input.get("toAccountId"),
                text(input, "toNumber"),
            ) {
                (Some(_), None, None) => JointTarget::Character(character(input, "toCharacterId")?),
                (None, Some(_), None) => JointTarget::Account(account(input, "toAccountId")?),
                (None, None, Some(n))
                    if fsx_domain::profile::PublicNumber::parse(n).is_ok() && n.len() <= 16 =>
                {
                    JointTarget::Number(n.to_owned())
                }
                _ => {
                    return Err(invalid(
                        "give exactly one of toCharacterId, toAccountId and toNumber",
                    ));
                }
            };
            MoneyCall::JointTransfer(JointTransfer {
                account: account(input, "accountId")?,
                to,
                amount: amount(input)?,
                reason: reason(input)?,
            })
        }
        _ => return Err(Refusal::new(ErrorCode::Unsupported, "unknown method")),
    };
    Ok(MoneyCommand::Call {
        at,
        resource,
        operation: operation.ok_or_else(|| invalid("operationId is required"))?,
        call,
    }
    .into())
}

/// `money.setPayroll`, resource-level: `characterId, paused, reason`.
pub fn payroll_command(
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    let all = ["characterId", "paused", "reason"];
    fields(input, &all, &all)?;
    let paused = match input.get("paused") {
        Some(Value::Bool(b)) => *b,
        _ => return Err(invalid("paused must be a boolean")),
    };
    Ok(MoneyCommand::SetPayroll {
        resource,
        operation: operation.ok_or_else(|| invalid("operationId is required"))?,
        input: SetPayroll {
            character: character(input, "characterId")?,
            paused,
            reason: reason(input)?,
        },
    }
    .into())
}
