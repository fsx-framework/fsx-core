// SPDX-License-Identifier: GPL-3.0-only
//! Money at the server boundary: account kinds, payroll, group accounts and
//! resource budgets from the configuration, the `money.*` and `invoice.*`
//! wire inputs and results, the budget filter, and the account-kind sync at
//! `init`, `migrate --apply` and `serve`.

use crate::config::{Config, ConfigError, Resource};
use crate::log;
use fsx_core::executor::{At, Command, MoneyCommand, Response};
use fsx_core::money::{InvoiceRole, MoneyCall};
use fsx_core::outcome::Refusal;
use fsx_domain::groups::{Grade, GroupId, Label};
use fsx_domain::money::{
    AccountKind, Budget, CancelResourceInvoice, ChargeMoney, CloseInvoice, CreateInvoice,
    CreateResourceInvoice, DEFAULT_PAYROLL_MINUTES, Direction, GroupAccount, GroupMove,
    InvoiceAction, InvoiceId, InvoiceLabel, KindDef, Kinds, MAX_KINDS, MoneyReason, MoveMoney,
    PAYROLL_MINUTES, PayMoney, PayrollSettings, PayrollSource, parse_floor,
};
use fsx_protocol::{Object, Value};
use fsx_storage::StorageError;
use fsx_storage::money::{DEFAULT_KIND, GroupMoney, Money};
use fsx_storage::rusqlite::Connection;
use fsx_types::{Amount, CharacterId, ErrorCode, MAX_AMOUNT, OperationId, ResourceName};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;

fn fail<T>(msg: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(msg.into()))
}

/// `[economy.accounts.<kind>]`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawAccount {
    label: String,
    #[serde(default)]
    transferable: bool,
    #[serde(default)]
    cash: bool,
    #[serde(default)]
    allow_negative: bool,
    #[serde(default)]
    floor: Option<String>,
}

/// `[economy.payroll]`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawPayroll {
    #[serde(default)]
    interval_minutes: Option<i64>,
    #[serde(default)]
    off_duty_ratio: Option<i64>,
    #[serde(default)]
    source: Option<String>,
}

/// A grade of `[groups.<id>.grades]`: a label, or `{ label, salary }`.
#[derive(Deserialize)]
#[serde(untagged)]
pub enum RawGrade {
    Label(String),
    Table(RawGradeTable),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawGradeTable {
    label: String,
    #[serde(default)]
    salary: Option<String>,
    /// Paid off duty instead of the payroll ratio.
    #[serde(default)]
    off_duty_pay: Option<String>,
}

impl RawGrade {
    pub fn label(&self) -> &str {
        match self {
            RawGrade::Label(l) => l,
            RawGrade::Table(t) => &t.label,
        }
    }

    pub fn salary(&self) -> Option<&str> {
        match self {
            RawGrade::Label(_) => None,
            RawGrade::Table(t) => t.salary.as_deref(),
        }
    }

    pub fn off_duty_pay(&self) -> Option<&str> {
        match self {
            RawGrade::Label(_) => None,
            RawGrade::Table(t) => t.off_duty_pay.as_deref(),
        }
    }
}

/// The money keys of `[economy]`, taken out before the rest is validated.
#[derive(Default)]
pub struct RawMoney {
    pub default_account: Option<String>,
    pub accounts: BTreeMap<String, RawAccount>,
    pub payroll: Option<RawPayroll>,
    pub joint_accounts: Option<crate::accounts::RawJoint>,
}

/// The money keys of one `[groups.<id>]`.
pub struct RawGroupMoney {
    pub account: Option<bool>,
    pub account_min_grade: Option<i64>,
    pub manager_min_grade: Option<u8>,
    /// Salary text by grade, for grades written as tables with a salary.
    pub salaries: Vec<(u32, String)>,
    /// `off_duty_pay` text by grade.
    pub off_duty: Vec<(u32, String)>,
    pub grades: usize,
}

/// One validated account kind, as the digest sees it.
#[derive(Clone, Debug, Serialize)]
pub struct AccountConfig {
    pub label: String,
    pub transferable: bool,
    pub cash: bool,
    pub floor: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct PayrollConfig {
    pub interval_minutes: u32,
    pub off_duty_ratio: u8,
    pub source: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct GroupMoneyConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_min_grade: Option<u8>,
    /// Salary by grade in minor units; omitted when every grade earns 0.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub salaries: Vec<String>,
    /// `off_duty_pay` by grade; omitted when no grade sets one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub off_duty_pay: Vec<Option<String>>,
}

/// The effective money configuration. Omitted from the digest input when
/// nothing is configured, so earlier configurations keep their digest.
#[derive(Clone, Debug, Serialize)]
pub struct MoneyConfig {
    pub default_account: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub accounts: BTreeMap<String, AccountConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payroll: Option<PayrollConfig>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub groups: BTreeMap<String, GroupMoneyConfig>,
    /// `[economy.joint_accounts]`.
    #[serde(skip_serializing_if = "crate::accounts::JointConfig::is_default")]
    pub joint_accounts: crate::accounts::JointConfig,
    /// The same, validated, for storage.
    #[serde(skip)]
    pub money: Money,
}

impl Default for MoneyConfig {
    fn default() -> MoneyConfig {
        MoneyConfig {
            default_account: DEFAULT_KIND.into(),
            accounts: BTreeMap::new(),
            payroll: None,
            groups: BTreeMap::new(),
            joint_accounts: crate::accounts::JointConfig::default(),
            money: Money::implicit(),
        }
    }
}

impl MoneyConfig {
    pub fn is_default(&self) -> bool {
        self.default_account == DEFAULT_KIND
            && self.accounts.is_empty()
            && self.payroll.is_none()
            && self.groups.is_empty()
            && self.joint_accounts.is_default()
    }
}

/// `[resources.<name>.budgets]`, validated.
#[derive(Clone, Debug, Serialize)]
pub struct Budgets {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pay_per_hour: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pay_per_call: Option<String>,
    #[serde(skip)]
    pub budget: Budget,
}

/// Take the money keys out of `[economy]`.
pub fn take(raw: &mut crate::economy::RawEconomy) -> RawMoney {
    RawMoney {
        default_account: raw.default_account.take(),
        accounts: std::mem::take(&mut raw.accounts),
        payroll: raw.payroll.take(),
        joint_accounts: raw.joint_accounts.take(),
    }
}

/// A canonical decimal string of minor units from 0 to the amount limit.
fn minor(text: &str) -> Option<u64> {
    fsx_types::num::parse_decimal("amount", text, MAX_AMOUNT).ok()
}

/// Validate the money settings of `[economy]` and `[groups.<id>]`.
pub fn config(
    raw: Option<RawMoney>,
    groups: BTreeMap<String, RawGroupMoney>,
    enabled: &[String],
) -> Result<MoneyConfig, ConfigError> {
    let on = |m: &str| enabled.iter().any(|e| e == m);
    let raw = raw.unwrap_or_default();
    let default_text = raw.default_account.unwrap_or_else(|| DEFAULT_KIND.into());
    let default = AccountKind::parse(&default_text).map_err(|_| {
        ConfigError(
            "economy.default_account must be 1 to 32 characters of a-z, 0-9 or _, starting with a letter"
                .into(),
        )
    })?;
    let mut accounts = BTreeMap::new();
    let mut defs = Vec::new();
    if raw.accounts.len() > MAX_KINDS {
        return fail(format!("economy.accounts: at most {MAX_KINDS} kinds"));
    }
    for (key, a) in raw.accounts {
        let id =
            AccountKind::parse(&key).map_err(|e| ConfigError(format!("economy.accounts: {e}")))?;
        let label = Label::parse(&a.label)
            .map_err(|e| ConfigError(format!("economy.accounts.{id}.label: {e}")))?;
        let floor = match (a.allow_negative, a.floor.as_deref()) {
            (false, None) => 0,
            (false, Some(_)) => {
                return fail(format!(
                    "economy.accounts.{id}.floor needs allow_negative = true"
                ));
            }
            (true, None) => {
                return fail(format!(
                    "economy.accounts.{id}: allow_negative needs a floor"
                ));
            }
            (true, Some(f)) => parse_floor(f)
                .map_err(|e| ConfigError(format!("economy.accounts.{id}.floor: {e}")))?,
        };
        accounts.insert(
            id.as_str().to_owned(),
            AccountConfig {
                label: label.as_str().to_owned(),
                transferable: a.transferable,
                cash: a.cash,
                floor: floor.to_string(),
            },
        );
        defs.push(KindDef {
            id,
            label,
            transferable: a.transferable,
            cash: a.cash,
            floor,
        });
    }
    let kinds = if defs.is_empty() {
        Kinds::implicit(default)
    } else {
        Kinds::new(defs, default).map_err(|e| ConfigError(format!("economy.accounts: {e}")))?
    };
    let payroll = match raw.payroll {
        None => None,
        Some(p) => {
            if !on("groups") {
                return fail("economy.payroll pays group grades and needs module groups");
            }
            let minutes = p
                .interval_minutes
                .unwrap_or(i64::from(DEFAULT_PAYROLL_MINUTES));
            let interval_minutes = u32::try_from(minutes)
                .ok()
                .filter(|m| PAYROLL_MINUTES.contains(m))
                .ok_or_else(|| {
                    ConfigError("economy.payroll.interval_minutes must be from 5 to 120".into())
                })?;
            let off_duty_ratio = u8::try_from(p.off_duty_ratio.unwrap_or(0))
                .ok()
                .filter(|r| *r <= 100)
                .ok_or_else(|| {
                    ConfigError("economy.payroll.off_duty_ratio must be from 0 to 100".into())
                })?;
            let source = match p.source.as_deref() {
                None => PayrollSource::Issuance,
                Some(s) => PayrollSource::parse(s).ok_or_else(|| {
                    ConfigError("economy.payroll.source must be issuance or group".into())
                })?,
            };
            Some(PayrollSettings {
                interval_minutes,
                off_duty_ratio,
                source,
            })
        }
    };
    let mut group_config = BTreeMap::new();
    let mut group_money = BTreeMap::new();
    for (key, g) in groups {
        let account = match (g.account, g.account_min_grade) {
            (None | Some(false), None) => None,
            (None | Some(false), Some(_)) => {
                return fail(format!(
                    "groups.{key}.account_min_grade needs account = true"
                ));
            }
            (Some(true), min) => {
                if !on("economy") {
                    return fail(format!(
                        "groups.{key}.account needs module economy, which is not enabled"
                    ));
                }
                let min = min
                    .or(g.manager_min_grade.map(i64::from))
                    .ok_or_else(|| {
                        ConfigError(format!(
                            "groups.{key}.account_min_grade is required: the group has an account and no manager_min_grade"
                        ))
                    })?;
                let grade = u32::try_from(min)
                    .ok()
                    .filter(|n| (*n as usize) < g.grades)
                    .and_then(|n| Grade::new(n).ok())
                    .ok_or_else(|| {
                        ConfigError(format!(
                            "groups.{key}.account_min_grade must name one of its grades"
                        ))
                    })?;
                Some(GroupAccount { min_grade: grade })
            }
        };
        let mut salaries = vec![0u64; g.grades];
        for (n, text) in &g.salaries {
            let s = minor(text).ok_or_else(|| {
                ConfigError(format!(
                    "groups.{key}.grades.{n}.salary must be a decimal string of minor units up to 9000000000000"
                ))
            })?;
            if let Some(slot) = salaries.get_mut(*n as usize) {
                *slot = s;
            }
        }
        let mut off_duty: Vec<Option<u64>> = vec![None; g.grades];
        for (n, text) in &g.off_duty {
            let pay = minor(text).ok_or_else(|| {
                ConfigError(format!(
                    "groups.{key}.grades.{n}.off_duty_pay must be a decimal string of minor units up to 9000000000000"
                ))
            })?;
            let salary = salaries.get(*n as usize).copied().unwrap_or(0);
            if pay > salary {
                return fail(format!(
                    "groups.{key}.grades.{n}.off_duty_pay must not exceed the grade's salary"
                ));
            }
            if let Some(slot) = off_duty.get_mut(*n as usize) {
                *slot = Some(pay);
            }
        }
        let paid = salaries.iter().any(|s| *s > 0);
        let off_set = off_duty.iter().any(Option::is_some);
        if (paid || off_set) && !on("economy") {
            return fail(format!(
                "groups.{key}: grade salaries need module economy, which is not enabled"
            ));
        }
        if account.is_none() && !paid {
            continue;
        }
        let off_duty = if off_set { off_duty } else { Vec::new() };
        let id = GroupId::parse(&key).map_err(|e| ConfigError(format!("groups: {e}")))?;
        group_config.insert(
            key.clone(),
            GroupMoneyConfig {
                account_min_grade: account.map(|a| a.min_grade.get()),
                salaries: if paid {
                    salaries.iter().map(u64::to_string).collect()
                } else {
                    Vec::new()
                },
                off_duty_pay: off_duty.iter().map(|p| p.map(|p| p.to_string())).collect(),
            },
        );
        group_money.insert(
            id,
            GroupMoney {
                account,
                salaries: if paid { salaries } else { Vec::new() },
                off_duty,
            },
        );
    }
    let explicit_kinds = !accounts.is_empty();
    Ok(MoneyConfig {
        default_account: default.as_str().to_owned(),
        accounts,
        payroll: payroll.map(|p| PayrollConfig {
            interval_minutes: p.interval_minutes,
            off_duty_ratio: p.off_duty_ratio,
            source: p.source.as_str().to_owned(),
        }),
        groups: group_config,
        joint_accounts: crate::accounts::config(raw.joint_accounts)?,
        money: Money {
            explicit_kinds,
            kinds,
            groups: group_money,
            payroll,
        },
    })
}

/// The money keys of `[resources.<name>.budgets]` (one table with the item
/// budgets, read by `items::budgets`): `pay_per_hour` and `pay_per_call`,
/// each optional, with the `money.pay` or `money.pay_any` grant.
pub fn budgets(
    name: &str,
    grants: &std::collections::BTreeSet<String>,
    pay_per_hour: Option<String>,
    pay_per_call: Option<String>,
) -> Result<Option<Budgets>, ConfigError> {
    if pay_per_hour.is_none() && pay_per_call.is_none() {
        return Ok(None);
    }
    if !["money.pay", "money.pay_any"]
        .iter()
        .any(|g| grants.contains(*g))
    {
        return fail(format!(
            "resources.{name}.budgets: pay budgets need the money.pay grant or money.pay_any"
        ));
    }
    let amount = |key: &str, text: &Option<String>| {
        let parse = |t: &String| {
            Amount::parse(t).map_err(|_| {
                ConfigError(format!(
                    "resources.{name}.budgets.{key} must be a decimal string of minor units from 1 to 9000000000000"
                ))
            })
        };
        text.as_ref().map(parse).transpose()
    };
    let budget = Budget {
        per_hour: amount("pay_per_hour", &pay_per_hour)?,
        per_call: amount("pay_per_call", &pay_per_call)?,
    };
    if let (Some(call), Some(hour)) = (budget.per_call, budget.per_hour)
        && call > hour
    {
        return fail(format!(
            "resources.{name}.budgets: pay_per_call cannot exceed pay_per_hour"
        ));
    }
    Ok(Some(Budgets {
        pay_per_hour,
        pay_per_call,
        budget,
    }))
}

/// The storage economy settings with the configured kinds, group accounts
/// and payroll, when the economy module is on.
pub fn settings(cfg: &Config) -> Option<fsx_storage::economy::Settings> {
    cfg.economy
        .map(|e| e.settings().with_money(cfg.money.money.clone()))
}

pub(crate) fn invalid(message: &'static str) -> Refusal {
    Refusal::new(ErrorCode::InvalidArgument, message)
}

/// Only `allowed` fields, and every one of `required`.
pub(crate) fn fields(input: &Object, allowed: &[&str], required: &[&str]) -> Result<(), Refusal> {
    if input.keys().any(|k| !allowed.contains(&k)) {
        return Err(invalid("unknown input field"));
    }
    if required.iter().any(|f| input.get(f).is_none()) {
        return Err(invalid("a required input field is missing"));
    }
    Ok(())
}

fn text<'a>(
    input: &'a Object,
    key: &str,
    message: &'static str,
) -> Result<Option<&'a str>, Refusal> {
    match input.get(key) {
        None => Ok(None),
        Some(Value::Str(s)) => Ok(Some(s)),
        Some(_) => Err(invalid(message)),
    }
}

pub(crate) fn kind(input: &Object, key: &str) -> Result<Option<AccountKind>, Refusal> {
    text(input, key, "an account kind must be a string")?
        .map(|s| AccountKind::parse(s).map_err(|_| invalid("an account kind is not valid")))
        .transpose()
}

pub(crate) fn amount(input: &Object) -> Result<Amount, Refusal> {
    match input.get("amount") {
        Some(Value::Str(s)) => Amount::parse(s).map_err(|_| {
            invalid("amount must be a canonical decimal string from 1 to 9000000000000")
        }),
        _ => Err(invalid("amount must be a decimal string")),
    }
}

pub(crate) fn reason(input: &Object) -> Result<MoneyReason, Refusal> {
    match input.get("reason") {
        Some(Value::Str(s)) => MoneyReason::parse(s)
            .map_err(|_| invalid("reason must be 1 to 48 characters of a-z, 0-9, ., _ or -")),
        _ => Err(invalid("reason must be a string")),
    }
}

pub(crate) fn character(input: &Object, key: &str) -> Result<Option<CharacterId>, Refusal> {
    text(input, key, "a character ID must be a string")?
        .map(|s| CharacterId::parse(s).map_err(|_| invalid("a character ID is not valid")))
        .transpose()
}

pub(crate) fn group(input: &Object, key: &str) -> Result<Option<GroupId>, Refusal> {
    text(input, key, "a group ID must be a string")?
        .map(|s| GroupId::parse(s).map_err(|_| invalid("a group ID is not valid")))
        .transpose()
}

fn cursor(input: &Object) -> Result<Option<String>, Refusal> {
    match input.get("cursor") {
        None => Ok(None),
        Some(Value::Str(s)) if !s.is_empty() && s.len() <= 96 => Ok(Some(s.clone())),
        _ => Err(invalid("cursor must be a short string")),
    }
}

/// Build the executor command of a `money.*` or `invoice.*` call (other
/// than `money.transfer` and `money.balance`).
pub fn command(
    method: &str,
    at: At,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    let required = |k: Option<AccountKind>| k.ok_or_else(|| invalid("kind is required"));
    let call = match method {
        "money.move" => {
            fields(input, &["from", "to", "amount"], &["from", "to", "amount"])?;
            MoneyCall::Move(
                MoveMoney::new(
                    required(kind(input, "from")?)?,
                    required(kind(input, "to")?)?,
                    amount(input)?,
                )
                .map_err(|_| invalid("from and to must be different kinds"))?,
            )
        }
        "money.pay" => {
            fields(
                input,
                &["characterId", "kind", "amount", "reason"],
                &["kind", "amount", "reason"],
            )?;
            MoneyCall::Pay(
                PayMoney {
                    target: character(input, "characterId")?,
                    kind: required(kind(input, "kind")?)?,
                    amount: amount(input)?,
                    reason: reason(input)?,
                },
                None,
            )
        }
        "money.charge" => {
            fields(
                input,
                &["characterId", "kind", "amount", "reason", "toGroup"],
                &["kind", "amount", "reason"],
            )?;
            MoneyCall::Charge(ChargeMoney {
                target: character(input, "characterId")?,
                kind: required(kind(input, "kind")?)?,
                amount: amount(input)?,
                reason: reason(input)?,
                to_group: group(input, "toGroup")?,
            })
        }
        "money.groupMove" => {
            let all = ["groupId", "direction", "amount"];
            fields(input, &all, &all)?;
            let direction = match input.get("direction") {
                Some(Value::Str(s)) => Direction::parse(s)
                    .map_err(|_| invalid("direction must be deposit or withdraw"))?,
                _ => return Err(invalid("direction must be a string")),
            };
            MoneyCall::GroupMove(GroupMove {
                group: group(input, "groupId")?.ok_or_else(|| invalid("groupId is required"))?,
                direction,
                amount: amount(input)?,
            })
        }
        "invoice.create" => {
            fields(
                input,
                &["toCharacterId", "amount", "reason", "fromGroup"],
                &["toCharacterId", "amount", "reason"],
            )?;
            MoneyCall::CreateInvoice(CreateInvoice {
                to: character(input, "toCharacterId")?
                    .ok_or_else(|| invalid("toCharacterId is required"))?,
                amount: amount(input)?,
                reason: reason(input)?,
                from_group: group(input, "fromGroup")?,
            })
        }
        "invoice.pay" | "invoice.cancel" => {
            fields(input, &["invoiceId"], &["invoiceId"])?;
            let invoice = match input.get("invoiceId") {
                Some(Value::Str(s)) => {
                    InvoiceId::parse(s).map_err(|_| invalid("invoiceId is not valid"))?
                }
                _ => return Err(invalid("invoiceId must be a string")),
            };
            let action = if method == "invoice.pay" {
                InvoiceAction::Pay
            } else {
                InvoiceAction::Cancel
            };
            MoneyCall::CloseInvoice(CloseInvoice { action, invoice })
        }
        "money.history" => {
            fields(input, &["kind", "cursor"], &[])?;
            return Ok(MoneyCommand::History {
                at,
                kind: kind(input, "kind")?,
                cursor: cursor(input)?,
            }
            .into());
        }
        "money.groupBalance" => {
            fields(input, &["groupId"], &["groupId"])?;
            return Ok(MoneyCommand::GroupBalance {
                at,
                group: group(input, "groupId")?.ok_or_else(|| invalid("groupId is required"))?,
            }
            .into());
        }
        "invoice.list" => {
            fields(input, &["role", "cursor"], &["role"])?;
            let role = match input.get("role") {
                Some(Value::Str(s)) => {
                    InvoiceRole::parse(s).ok_or_else(|| invalid("role must be received or sent"))?
                }
                _ => return Err(invalid("role must be a string")),
            };
            return Ok(MoneyCommand::Invoices {
                at,
                role,
                cursor: cursor(input)?,
            }
            .into());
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

fn invoice_id(input: &Object) -> Result<InvoiceId, Refusal> {
    match input.get("invoiceId") {
        Some(Value::Str(s)) => InvoiceId::parse(s).map_err(|_| invalid("invoiceId is not valid")),
        _ => Err(invalid("invoiceId must be a string")),
    }
}

/// Build the executor command of a resource-level invoice call:
/// `invoice.createAny` and `invoice.cancelAny`, in the calling resource's own
/// scope.
pub fn resource_command(
    method: &str,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    let call = match method {
        "invoice.createAny" => {
            fields(
                input,
                &["toCharacterId", "amount", "reason", "fromLabel", "toGroup"],
                &["toCharacterId", "amount", "reason", "fromLabel"],
            )?;
            let label = text(input, "fromLabel", "fromLabel must be a string")?
                .ok_or_else(|| invalid("fromLabel is required"))?;
            MoneyCall::CreateAny(CreateResourceInvoice {
                to: character(input, "toCharacterId")?
                    .ok_or_else(|| invalid("toCharacterId is required"))?,
                amount: amount(input)?,
                reason: reason(input)?,
                from_label: InvoiceLabel::parse(label).map_err(|_| {
                    invalid(
                        "fromLabel must be 1 to 64 printable characters, without quotes or backslashes",
                    )
                })?,
                to_group: group(input, "toGroup")?,
            })
        }
        "invoice.cancelAny" => {
            fields(input, &["invoiceId"], &["invoiceId"])?;
            MoneyCall::CancelAny(CancelResourceInvoice {
                invoice: invoice_id(input)?,
            })
        }
        _ => return Err(Refusal::new(ErrorCode::Unsupported, "unknown method")),
    };
    Ok(MoneyCommand::ResourceCall {
        resource,
        operation: operation.ok_or_else(|| invalid("operationId is required"))?,
        call,
    }
    .into())
}

/// The budget filter: `money.pay` and `money.payAny` take the calling
/// resource's configured budget, one for both. Without one they have no
/// limit: the grant alone decides who may pay.
pub fn budgeted(mut command: Command, resource: Option<&Resource>) -> Command {
    if let Command::Money(m) = &mut command
        && let MoneyCommand::Call { call, .. } | MoneyCommand::ResourceCall { call, .. } =
            m.as_mut()
        && let MoneyCall::Pay(_, budget) | MoneyCall::PayAny(_, budget) = call
    {
        let own = resource.and_then(|r| r.budgets.pay.as_ref());
        *budget = Some(own.map_or_else(Budget::default, |b| b.budget));
    }
    command
}

/// The wire `value` of a money read, or `None` for another response.
pub fn response_value(r: &Response) -> Option<serde_json::Value> {
    let page = |items: Vec<serde_json::Value>, next: &Option<String>| {
        let mut v = json!({ "items": items });
        if let Some(n) = next {
            v["nextCursor"] = n.clone().into();
        }
        v
    };
    Some(match r {
        Response::History { items, next } => {
            page(items.iter().map(|e| e.to_json()).collect(), next)
        }
        Response::Invoices { items, next } => {
            page(items.iter().map(|i| i.to_json()).collect(), next)
        }
        Response::GroupBalance {
            group,
            balance,
            currency,
        } => json!({
            "groupId": group.as_str(),
            "balance": balance.to_string(),
            "currency": currency.as_str(),
        }),
        _ => return None,
    })
}

fn plan_json(p: &fsx_storage::money::sync::KindPlan, default: &str) -> serde_json::Value {
    json!({"defaultAccount": default, "walletsAssigned": p.assigned})
}

/// Record the world's default kind and give wallets from before account
/// kinds that kind, once; refuse a configuration that would strand money.
/// Nothing without the economy module. The caller holds the world lock.
pub(crate) fn sync(
    cfg: &Config,
    conn: &mut Connection,
    now: i64,
) -> Result<Option<serde_json::Value>, StorageError> {
    let Some(settings) = settings(cfg) else {
        return Ok(None);
    };
    let plan = fsx_storage::money::sync::sync(conn, &settings, now)?;
    let value = plan_json(&plan, &cfg.money.default_account);
    if plan.assigned > 0 || plan.recorded.is_none() {
        log::event("money.kinds.synced", value.clone());
    }
    Ok(Some(value))
}

/// What [`sync`] would do, or its refusal, without writing (`check`).
pub(crate) fn pending(
    cfg: &Config,
    conn: &Connection,
) -> Result<Option<serde_json::Value>, StorageError> {
    let Some(settings) = settings(cfg) else {
        return Ok(None);
    };
    let plan = fsx_storage::money::sync::plan(conn, &settings)?;
    Ok(Some(plan_json(&plan, &cfg.money.default_account)))
}
