// SPDX-License-Identifier: GPL-3.0-only
//! The wire inputs of `money.payAny`, `money.chargeAny` and
//! `money.balanceAny`: resource-level calls on a character,
//! online or not, or a group account. `money_ext::budgeted` gives a pay
//! its budget.

use crate::money_ext::{amount, character, fields, group, invalid, kind, reason};
use fsx_core::executor::{Command, MoneyCommand};
use fsx_core::money::MoneyCall;
use fsx_core::outcome::Refusal;
use fsx_domain::money_any::{ChargeAny, MoneyHolder, PayAny};
use fsx_protocol::Object;
use fsx_types::{ErrorCode, OperationId, ResourceName};

/// Exactly one of `characterId` and `groupId`.
fn holder(input: &Object) -> Result<MoneyHolder, Refusal> {
    match (character(input, "characterId")?, group(input, "groupId")?) {
        (Some(c), None) => Ok(MoneyHolder::Character(c)),
        (None, Some(g)) => Ok(MoneyHolder::Group(g)),
        _ => Err(invalid(
            "exactly one of characterId and groupId is required",
        )),
    }
}

/// Build the executor command of a resource-level money call.
pub(crate) fn command(
    method: &str,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    let call = match method {
        "money.balanceAny" => {
            fields(input, &["characterId", "groupId"], &[])?;
            return Ok(MoneyCommand::BalanceAny {
                holder: holder(input)?,
            }
            .into());
        }
        "money.payAny" => {
            fields(
                input,
                &["characterId", "groupId", "kind", "amount", "reason"],
                &["amount", "reason"],
            )?;
            MoneyCall::PayAny(
                PayAny {
                    to: holder(input)?,
                    kind: kind(input, "kind")?,
                    amount: amount(input)?,
                    reason: reason(input)?,
                },
                None,
            )
        }
        "money.chargeAny" => {
            fields(
                input,
                &[
                    "characterId",
                    "groupId",
                    "kind",
                    "amount",
                    "reason",
                    "toGroup",
                ],
                &["amount", "reason"],
            )?;
            MoneyCall::ChargeAny(ChargeAny {
                from: holder(input)?,
                kind: kind(input, "kind")?,
                amount: amount(input)?,
                reason: reason(input)?,
                to_group: group(input, "toGroup")?,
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
