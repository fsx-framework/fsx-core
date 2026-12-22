// SPDX-License-Identifier: GPL-3.0-only
//! The economy module at the server boundary: its `[economy]` configuration,
//! the `money.*` wire inputs and results, and the offline `money open`
//! operator command.

use crate::config::{Config, ConfigError};
use crate::{Failure, USAGE, flag, log, unix_now};
use fsx_core::outcome::Refusal;
use fsx_domain::economy::{Currency, Floor, Transfer, TransferReason, WalletState};
use fsx_protocol::{Object, Value};
use fsx_storage::Access;
use fsx_types::{Amount, CharacterId, ErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// `[economy]` as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawEconomy {
    currency: String,
    minor_digits: u32,
    /// The lowest balance the clearing wallet may reach, as `"0"` or a
    /// negative decimal string. Absent means `"0"`: nothing can be issued
    /// until an operator sets an explicit floor.
    #[serde(default)]
    clearing_floor: Option<String>,
    /// The default account kind, the kinds and payroll, taken out by
    /// `money_ext::take` before the rest is validated.
    #[serde(default)]
    pub(crate) default_account: Option<String>,
    #[serde(default)]
    pub(crate) accounts: std::collections::BTreeMap<String, crate::money_ext::RawAccount>,
    #[serde(default)]
    pub(crate) payroll: Option<crate::money_ext::RawPayroll>,
    /// `[economy.joint_accounts]`.
    #[serde(default)]
    pub(crate) joint_accounts: Option<crate::accounts::RawJoint>,
}

/// The configured economy: one currency in integer minor units.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Economy {
    #[serde(serialize_with = "currency_str")]
    pub currency: Currency,
    pub minor_digits: u32,
    #[serde(serialize_with = "floor_str")]
    pub clearing_floor: Floor,
}

impl Economy {
    /// What the storage layer needs.
    pub fn settings(&self) -> fsx_storage::economy::Settings {
        fsx_storage::economy::Settings::new(self.currency, self.clearing_floor)
    }
}

fn currency_str<S: serde::Serializer>(c: &Currency, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(c.as_str())
}

fn floor_str<S: serde::Serializer>(f: &Floor, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&f.to_string())
}

/// Most minor digits a configured currency may declare.
pub const MAX_MINOR_DIGITS: u32 = 4;

fn bad<T>(msg: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(msg.into()))
}

/// Validate `[economy]`: required exactly when the module is enabled.
pub fn config(raw: Option<RawEconomy>, enabled: &[String]) -> Result<Option<Economy>, ConfigError> {
    let on = enabled.iter().any(|m| m == "economy");
    let raw = match (raw, on) {
        (None, false) => return Ok(None),
        (None, true) => {
            return bad("the economy module needs an [economy] table with its currency");
        }
        (Some(_), false) => return bad("[economy] is set but the economy module is not enabled"),
        (Some(raw), true) => raw,
    };
    let currency = Currency::parse(&raw.currency)
        .map_err(|_| ConfigError("economy.currency must be three uppercase letters".into()))?;
    if raw.minor_digits > MAX_MINOR_DIGITS {
        return bad(format!(
            "economy.minor_digits must be from 0 to {MAX_MINOR_DIGITS}"
        ));
    }
    let clearing_floor = match raw.clearing_floor.as_deref() {
        None => Floor::ZERO,
        Some(text) => Floor::parse(text).map_err(|_| {
            ConfigError("economy.clearing_floor must be \"0\" or a negative decimal string".into())
        })?,
    };
    Ok(Some(Economy {
        currency,
        minor_digits: raw.minor_digits,
        clearing_floor,
    }))
}

fn invalid(message: &'static str) -> Refusal {
    Refusal::new(ErrorCode::InvalidArgument, message)
}

/// The exact `money.transfer` input: `toCharacterId, amount, reason`.
/// Amounts are canonical decimal strings, never JSON numbers.
pub fn transfer_input(input: &Object) -> Result<Transfer, Refusal> {
    if input
        .keys()
        .any(|k| !matches!(k, "toCharacterId" | "amount" | "reason" | "kind"))
    {
        return Err(invalid("unknown input field"));
    }
    let to = match input.get("toCharacterId") {
        Some(Value::Str(s)) => {
            CharacterId::parse(s).map_err(|_| invalid("toCharacterId is not valid"))?
        }
        _ => return Err(invalid("toCharacterId must be a string")),
    };
    let amount = match input.get("amount") {
        Some(Value::Str(s)) => Amount::parse(s).map_err(|_| {
            invalid("amount must be a canonical decimal string from 1 to 9000000000000")
        })?,
        _ => return Err(invalid("amount must be a decimal string")),
    };
    let reason = match input.get("reason") {
        Some(Value::Str(s)) => {
            TransferReason::parse(s).map_err(|_| invalid("reason must be gift"))?
        }
        _ => return Err(invalid("reason must be a string")),
    };
    // An account kind, the default kind when omitted.
    let kind = crate::money_ext::kind(input, "kind")?;
    Ok(Transfer {
        to,
        amount,
        reason,
        kind,
    })
}

/// The wire `value` of a balance read.
pub fn balance_value(w: &WalletState) -> serde_json::Value {
    json!({"balance": w.balance.to_string(), "currency": w.currency.as_str()})
}

/// The single value of `name` among `flags`, or a usage error.
fn one<'a>(flags: &'a [String], name: &str) -> Result<&'a str, Failure> {
    let given = flags
        .iter()
        .filter(|f| f.strip_prefix(name).is_some_and(|r| r.starts_with('=')))
        .count();
    match (given, flag(flags, name)) {
        (1, Some(v)) => Ok(v),
        (0, _) => Err(Failure::Usage(format!("{name} is required\n{USAGE}"))),
        _ => Err(Failure::Usage(format!("{name} given twice"))),
    }
}

/// `fsx-server money open`: issue a character's (or, with `--merchant`, a
/// merchant's) audited opening balance from the clearing wallet, offline
/// under the world lock. Idempotent per holder: the same amount and reason
/// return the existing grant, whoever repeats it. The audit event names the
/// `--operator`.
pub fn open_command(cfg: &Config, flags: &[String]) -> Result<serde_json::Value, Failure> {
    let Some(economy) = cfg.economy else {
        return Err(Failure::Refused(
            "money open needs the economy module".into(),
        ));
    };
    let amount = Amount::parse(one(flags, "--amount")?).map_err(|_| {
        Failure::Usage("--amount must be a canonical decimal from 1 to 9000000000000".into())
    })?;
    let reason = one(flags, "--reason")?;
    let operator = crate::operator(flags)?;
    // A merchant's opening is the `shop stock` command.
    if flag(flags, "--merchant").is_some() {
        if flag(flags, "--character").is_some() {
            return Err(Failure::Usage(
                "give either --character or --merchant, not both".into(),
            ));
        }
        let merchant = crate::shop::merchant_flag(flags)?;
        return crate::shop::open_merchant(cfg, &economy, &merchant, amount, reason, &operator);
    }
    let character = CharacterId::parse(one(flags, "--character")?)
        .map_err(|_| Failure::Usage("--character is not a valid character ID".into()))?;
    let (lock, mut conn) = crate::open_owned(cfg, Access::ReadWrite)?;
    fsx_storage::identify(&conn, &cfg.world)?;
    fsx_storage::economy::check_currency(&conn, economy.currency)?;
    let o = fsx_storage::economy::open_balance(
        &mut conn,
        &crate::money_ext::settings(cfg).unwrap_or_else(|| economy.settings()),
        &character,
        amount,
        reason,
        &operator,
        unix_now(),
    )?;
    drop(conn);
    drop(lock);
    log::event(
        "money.opened",
        json!({"created": o.created, "ledgerId": o.ledger_id}),
    );
    Ok(json!({
        "ok": true,
        "created": o.created,
        "operator": operator.as_str(),
        "opening": {
            "characterId": o.character.as_str(),
            "amount": o.amount.to_string(),
            "currency": o.currency.as_str(),
            "ledgerId": o.ledger_id,
            "sequence": o.sequence.to_string(),
        },
        "clearingBalance": o.clearing.to_string(),
    }))
}
