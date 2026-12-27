// SPDX-License-Identifier: GPL-3.0-only
//! Money commands on the executor: account kinds, pay and charges, group
//! accounts, invoices, history and payroll.
//!
//! The server checks the resource's grant, its budget and the configured
//! kinds and group accounts before it submits a call; the executor derives
//! the actor from the session's ready view. A durable call is one storage
//! transaction answered like any durable command. After a new commit the
//! job publishes the views it changed (the actor first), then its `money`
//! events, both ahead of its result.
//!
//! Payroll runs in executor order when the server's timer asks: the
//! interval holding the current time runs at most once ever, at the first
//! tick in it when a selected character is owed a salary, for the
//! characters selected at that moment with their session duty. Its view
//! changes and events go out on the timer's own ordered path, in bounded
//! batches.

use super::{At, Command, Response, Worker, answer, committed};
use crate::money::{
    InvoiceRole, MoneyCall, MoneyEvent, PAGE, PayrollCandidate, cursor as page_cursor, parse_cursor,
};
use crate::outcome::{Fault, Refusal};
use crate::projection::Fields;
use crate::recent::digest16;
use crate::storage::{Actor, Scope, Storage};
use fsx_domain::groups::GroupId;
use fsx_domain::joint::{JointAccountId, SetPayroll};
use fsx_domain::money::AccountKind;
use fsx_domain::money_any::MoneyHolder;
use fsx_types::{CharacterId, ErrorCode, OperationId, ResourceName};

/// `money` events per frame, and views per payroll change batch.
pub const MONEY_EVENTS_PER_FRAME: usize = 32;
pub const PAYROLL_VIEWS_PER_BATCH: usize = 16;

/// Money work for the executor.
#[derive(Clone, Debug)]
pub enum MoneyCommand {
    /// A durable money call by the session's ready character.
    Call {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        call: MoneyCall,
    },
    /// One page of the ready character's ledger entries, one kind or all.
    History {
        at: At,
        kind: Option<AccountKind>,
        cursor: Option<String>,
    },
    /// A group account's balance, for a member at its minimum grade.
    GroupBalance { at: At, group: GroupId },
    /// A resource-level money call in the resource's own scope
    /// (`invoice.createAny`, `invoice.cancelAny`, `money.payAny`,
    /// `money.chargeAny`).
    ResourceCall {
        resource: ResourceName,
        operation: OperationId,
        call: MoneyCall,
    },
    /// `money.balanceAny`: a character's or a group account's balances,
    /// resource-level.
    BalanceAny { holder: MoneyHolder },
    /// One page of the ready character's received or sent invoices.
    Invoices {
        at: At,
        role: InvoiceRole,
        cursor: Option<String>,
    },
    /// The payroll timer. No actor, no result value.
    Payroll,
    /// `money.setPayroll`: a staff pause or resume, resource-level.
    SetPayroll {
        resource: ResourceName,
        operation: OperationId,
        input: SetPayroll,
    },
    /// `accounts.list` (every joint account of the actor) or
    /// `accounts.get` (one, with its members).
    JointAccounts {
        at: At,
        account: Option<JointAccountId>,
    },
    /// `accounts.history`: one page of a joint account's entries.
    JointHistory {
        at: At,
        account: JointAccountId,
        cursor: Option<String>,
    },
}

impl MoneyCommand {
    pub fn mutates(&self) -> bool {
        matches!(
            self,
            MoneyCommand::Call { .. }
                | MoneyCommand::ResourceCall { .. }
                | MoneyCommand::Payroll
                | MoneyCommand::SetPayroll { .. }
        )
    }

    /// A static name for the command's kind, for bounded diagnostics.
    pub fn label(&self) -> &'static str {
        match self {
            MoneyCommand::Call { .. } => "money.call",
            MoneyCommand::ResourceCall { .. } => "money.resourceCall",
            MoneyCommand::History { .. } => "money.history",
            MoneyCommand::GroupBalance { .. } => "money.groupBalance",
            MoneyCommand::BalanceAny { .. } => "money.balanceAny",
            MoneyCommand::Invoices { .. } => "invoice.list",
            MoneyCommand::Payroll => "payroll",
            MoneyCommand::SetPayroll { .. } => "money.setPayroll",
            MoneyCommand::JointAccounts { account: None, .. } => "accounts.list",
            MoneyCommand::JointAccounts { .. } => "accounts.get",
            MoneyCommand::JointHistory { .. } => "accounts.history",
        }
    }
}

impl From<MoneyCommand> for Command {
    fn from(c: MoneyCommand) -> Command {
        Command::Money(Box::new(c))
    }
}

fn stale_cursor() -> Response {
    Response::Refused(Refusal::new(
        ErrorCode::StaleCursor,
        "cursor does not belong to this query",
    ))
}

impl<S: Storage> Worker<S> {
    pub(super) fn money_command(
        &mut self,
        command: MoneyCommand,
        now: i64,
    ) -> Result<Response, Fault> {
        match command {
            MoneyCommand::Call {
                at,
                resource,
                operation,
                call,
            } => {
                let character = match self.ready(&at) {
                    Ok(c) => c,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                let scope = Scope {
                    actor: Actor::Character(character),
                    resource,
                    operation,
                };
                let outcome = self.storage.money_call(&scope, &self.era, &call, now)?;
                if committed(&outcome.answer) {
                    self.publish_after(&at, &outcome.affected, Fields::MONEY)?;
                }
                self.publish_money(outcome.events);
                Ok(answer(outcome.answer))
            }
            MoneyCommand::ResourceCall {
                resource,
                operation,
                call,
            } => {
                let scope = super::session_checks::resource_scope(resource, operation);
                let outcome = self.storage.money_call(&scope, &self.era, &call, now)?;
                if committed(&outcome.answer) {
                    self.publish_views(&outcome.affected, Fields::MONEY)?;
                }
                self.publish_money(outcome.events);
                Ok(answer(outcome.answer))
            }
            MoneyCommand::History { at, kind, cursor } => {
                let character = match self.ready(&at) {
                    Ok(c) => c,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                let binding = digest16(&format!(
                    "money.history\u{0}{}\u{0}{}",
                    character.as_str(),
                    kind.as_ref().map_or("", AccountKind::as_str)
                ));
                let before = match cursor.as_deref() {
                    None => None,
                    Some(c) => match parse_cursor(c, &binding, true) {
                        Some(key) => Some(key),
                        None => return Ok(stale_cursor()),
                    },
                };
                let mut items =
                    match self
                        .storage
                        .money_history(&character, kind.as_ref(), before, PAGE + 1)?
                    {
                        Ok(items) => items,
                        Err(r) => return Ok(Response::Refused(r)),
                    };
                let next =
                    page_end(&mut items).map(|e| page_cursor(e.sequence, Some(e.line), &binding));
                Ok(Response::History { items, next })
            }
            MoneyCommand::GroupBalance { at, group } => {
                let character = match self.ready(&at) {
                    Ok(c) => c,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                Ok(match self.storage.group_balance(&character, &group)? {
                    Ok((balance, currency)) => Response::GroupBalance {
                        group,
                        balance,
                        currency,
                    },
                    Err(r) => Response::Refused(r),
                })
            }
            MoneyCommand::BalanceAny { holder } => {
                Ok(match self.storage.holder_balances(&holder)? {
                    Ok(b) => Response::Value(b.to_json()),
                    Err(r) => Response::Refused(r),
                })
            }
            MoneyCommand::Invoices { at, role, cursor } => {
                let character = match self.ready(&at) {
                    Ok(c) => c,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                let binding = digest16(&format!(
                    "invoice.list\u{0}{}\u{0}{}",
                    character.as_str(),
                    role.as_str()
                ));
                let before = match cursor.as_deref() {
                    None => None,
                    Some(c) => match parse_cursor(c, &binding, false) {
                        Some((sequence, _)) => Some(sequence),
                        None => return Ok(stale_cursor()),
                    },
                };
                let mut items = match self.storage.invoices(&character, role, before, PAGE + 1)? {
                    Ok(items) => items,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                let next = page_end(&mut items).map(|i| page_cursor(i.sequence, None, &binding));
                Ok(Response::Invoices { items, next })
            }
            MoneyCommand::Payroll => self.payroll(now),
            MoneyCommand::SetPayroll {
                resource,
                operation,
                input,
            } => {
                let scope = super::session_checks::resource_scope(resource, operation);
                let a = self.storage.set_payroll(&scope, &self.era, &input, now)?;
                Ok(answer(a))
            }
            MoneyCommand::JointAccounts { at, account } => {
                let character = match self.ready(&at) {
                    Ok(c) => c,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                let one = account.is_some();
                Ok(
                    match self.storage.joint_accounts(&character, account.as_ref())? {
                        Ok(list) if one => match list.first() {
                            Some(v) => Response::Value(v.to_json()),
                            None => Response::Refused(Refusal::new(
                                ErrorCode::InvalidArgument,
                                "unknown account",
                            )),
                        },
                        Ok(list) => Response::Value(serde_json::json!({
                            "items": list.iter().map(|v| v.to_json()).collect::<Vec<_>>(),
                        })),
                        Err(r) => Response::Refused(r),
                    },
                )
            }
            MoneyCommand::JointHistory {
                at,
                account,
                cursor,
            } => {
                let character = match self.ready(&at) {
                    Ok(c) => c,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                let binding = digest16(&format!(
                    "accounts.history\u{0}{}\u{0}{}",
                    character.as_str(),
                    account.as_str()
                ));
                let before = match cursor.as_deref() {
                    None => None,
                    Some(c) => match parse_cursor(c, &binding, true) {
                        Some(key) => Some(key),
                        None => return Ok(stale_cursor()),
                    },
                };
                let mut items =
                    match self
                        .storage
                        .joint_history(&character, &account, before, PAGE + 1)?
                    {
                        Ok(items) => items,
                        Err(r) => return Ok(Response::Refused(r)),
                    };
                let next =
                    page_end(&mut items).map(|e| page_cursor(e.sequence, Some(e.line), &binding));
                Ok(Response::History { items, next })
            }
        }
    }

    /// After a job that may have posted money: one `money.changed` per
    /// posting to a character, group or joint account wallet in each ledger
    /// transaction committed since the last one published, on the job's
    /// ordered path ahead of its result. The ledger head is read once, before
    /// the first such job, so a transaction is published once, by the job
    /// that committed it.
    pub(super) fn publish_ledger(&mut self) -> Result<(), Fault> {
        let Some(seen) = self.ledger_seen else {
            return Ok(());
        };
        let changes = self.storage.money_changes(seen)?;
        let Some(last) = changes.last() else {
            return Ok(());
        };
        self.ledger_seen = Some(last.sequence.max(seen));
        self.publish_money(changes.into_iter().map(MoneyEvent::Changed).collect());
        Ok(())
    }

    /// Run the current interval's payroll if it has not run.
    fn payroll(&mut self, now: i64) -> Result<Response, Fault> {
        let Some(settings) = self.storage.payroll_settings() else {
            return Ok(Response::Payroll(0));
        };
        let start = settings.interval_start(self.clock.now_ms());
        let mut selected: Vec<CharacterId> = self.registry.views().characters().cloned().collect();
        selected.sort();
        let candidates: Vec<PayrollCandidate> = selected
            .into_iter()
            .map(|character| {
                let on_duty = self
                    .registry
                    .roster()
                    .view(&character)
                    .is_some_and(|v| v.duty && v.state.job_group().is_some());
                PayrollCandidate { character, on_duty }
            })
            .collect();
        let outcome = self
            .storage
            .run_payroll(&self.era, start, &candidates, now)?;
        for batch in outcome.paid.chunks(PAYROLL_VIEWS_PER_BATCH) {
            self.publish_views(batch, Fields::MONEY)?;
        }
        let paid = outcome.paid.len();
        self.publish_money(outcome.events);
        Ok(Response::Payroll(paid))
    }

    /// Hand `money` events to the job's ordered path, at most
    /// [`MONEY_EVENTS_PER_FRAME`] at a time.
    fn publish_money(&mut self, events: Vec<MoneyEvent>) {
        if events.is_empty() {
            return;
        }
        if let Some(sink) = self.money.as_mut() {
            for chunk in events.chunks(MONEY_EVENTS_PER_FRAME) {
                // A refused hand-off means the link is gone; resources reread.
                if !sink(chunk.to_vec()) {
                    break;
                }
            }
        }
    }
}

/// Keep one page of `items` (which holds up to `PAGE + 1`) and return the
/// last kept item when more follow.
fn page_end<T>(items: &mut Vec<T>) -> Option<&T> {
    if items.len() > PAGE as usize {
        items.truncate(PAGE as usize);
        items.last()
    } else {
        None
    }
}
