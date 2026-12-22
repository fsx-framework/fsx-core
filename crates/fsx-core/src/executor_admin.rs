// SPDX-License-Identifier: GPL-3.0-only
//! Licences, anti-cheat bans, character admin and account data on the
//! executor.
//!
//! The server checks grants and resolves the configuration (a licence's
//! issuers and expiry) before it submits. A licence change with a session
//! acts for a ready actor, who must hold an issuer group of the licence at
//! its grade now (from the roster, in executor order); without a session
//! it is the resource's. Bans and character admin are resource-level.
//! Account data acts for a selecting or ready session's account. A new
//! commit publishes the views it changed and sends its `identity` event
//! ahead of the result.

use super::identity_commands::{entries_json, fit_page, parse_key_cursor, stale};
use super::session_checks::resource_scope;
use super::{At, Command, Response, Worker, answer, committed, refused};
use crate::admin::{Authority, BanSubject, IdentityEvent, LicenseView};
use crate::outcome::{Answer, Fault};
use crate::projection::Fields;
use crate::recent::digest16;
use crate::registry::SessionState;
use crate::storage::{Actor, Scope, Storage};
use fsx_domain::admin::{
    AnyTarget, BanAny, ChangeLicense, ForceDelete, LicenseId, Rename, SetSlots,
};
use fsx_domain::data::{self, DataKey, Namespace, SetAccountData};
use fsx_domain::groups::{Grade, GroupId};
use fsx_domain::moderation::BanId;
use fsx_domain::profile::Lookup;
use fsx_types::{AccountId, CharacterId, ErrorCode, OperationId, ResourceName};
use serde_json::{Map, Value, json};

/// Identity administration work for the executor.
#[derive(Clone, Debug)]
pub enum AdminCommand {
    /// `licenses.issue`, `licenses.suspend` or `licenses.revoke`: with a
    /// session, for its ready actor, who must hold one of `issuers` at
    /// `min_grade`; without one, the resource's.
    License {
        at: Option<At>,
        resource: ResourceName,
        operation: OperationId,
        input: ChangeLicense,
        issuers: Vec<GroupId>,
        min_grade: Grade,
    },
    /// `licenses.list`, resource-level.
    Licenses { character: CharacterId },
    /// `licenses.check`, resource-level: by number or ID, one licence or
    /// all.
    Check {
        query: Lookup,
        license: Option<LicenseId>,
    },
    /// `moderation.banAny`, resource-level.
    BanAny {
        resource: ResourceName,
        operation: OperationId,
        input: BanAny,
    },
    Rename {
        resource: ResourceName,
        operation: OperationId,
        input: Rename,
    },
    ForceDelete {
        resource: ResourceName,
        operation: OperationId,
        input: ForceDelete,
    },
    SetSlots {
        resource: ResourceName,
        operation: OperationId,
        input: SetSlots,
    },
    /// `data.getAccount` for the session's account. The server has
    /// checked the namespace filter.
    DataGet {
        at: At,
        namespace: Namespace,
        keys: Option<Vec<DataKey>>,
        cursor: Option<String>,
    },
    /// `data.setAccount` in the caller's own namespace.
    DataSet {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: SetAccountData,
    },
}

impl AdminCommand {
    pub fn mutates(&self) -> bool {
        !matches!(
            self,
            AdminCommand::Licenses { .. }
                | AdminCommand::Check { .. }
                | AdminCommand::DataGet { .. }
        )
    }

    /// A static name for the command's kind, for bounded diagnostics.
    pub fn label(&self) -> &'static str {
        match self {
            AdminCommand::License { input, .. } => input.action.command(),
            AdminCommand::Licenses { .. } => "licenses.list",
            AdminCommand::Check { .. } => "licenses.check",
            AdminCommand::BanAny { .. } => "moderation.banAny",
            AdminCommand::Rename { .. } => "character.rename",
            AdminCommand::ForceDelete { .. } => "character.forceDelete",
            AdminCommand::SetSlots { .. } => "character.setSlots",
            AdminCommand::DataGet { .. } => "data.getAccount",
            AdminCommand::DataSet { .. } => "data.setAccount",
        }
    }
}

impl From<AdminCommand> for Command {
    fn from(c: AdminCommand) -> Command {
        Command::Admin(Box::new(c))
    }
}

/// One licence as `licenses.list` shows it: stored values, what it is now
/// and whether it is valid.
fn license_item(l: &LicenseView, now_ms: i64) -> Value {
    let r = &l.record;
    json!({
        "licenseId": r.license.as_str(),
        "label": l.label,
        "status": r.status.as_str(),
        "effective": r.effective(now_ms),
        "valid": r.valid_at(now_ms),
        "issuedAt": r.issued_at_ms.to_string(),
        "expiresAt": r.expires_at_ms.map(|t| t.to_string()),
        "suspendedUntil": r.suspended_until_ms.map(|t| t.to_string()),
        "version": r.version.to_string(),
    })
}

impl<S: Storage> Worker<S> {
    pub(super) fn admin_command(&mut self, command: AdminCommand) -> Result<Response, Fault> {
        let now_ms = self.clock.now_ms();
        Ok(match command {
            AdminCommand::License {
                at,
                resource,
                operation,
                input,
                issuers,
                min_grade,
            } => {
                let (scope, authority) = match &at {
                    None => (resource_scope(resource, operation), Authority::Resource),
                    Some(at) => {
                        let actor = match self.ready(at) {
                            Ok(c) => c,
                            Err(r) => return Ok(Response::Refused(r)),
                        };
                        let allowed = self.registry.roster().view(&actor).is_some_and(|v| {
                            v.state.memberships.iter().any(|m| {
                                issuers.contains(&m.group) && m.grade.get() >= min_grade.get()
                            })
                        });
                        let scope = Scope {
                            actor: Actor::Character(actor),
                            resource,
                            operation,
                        };
                        (scope, Authority::Issuer { allowed })
                    }
                };
                let target = input.character.clone();
                let (a, event) = self
                    .storage
                    .change_license(&scope, &self.era, &input, authority, now_ms)?;
                if let Some(event) = event.filter(|_| committed(&a)) {
                    match &at {
                        Some(at) => self.publish_after(at, &[target], Fields::LICENSES)?,
                        None => self.publish_views(&[target], Fields::LICENSES)?,
                    }
                    self.send_identity(event);
                }
                answer(a)
            }
            AdminCommand::Licenses { character } => {
                if !self.storage.active_character(&character)? {
                    return Ok(refused(
                        ErrorCode::InvalidArgument,
                        "characterId is not an active character",
                    ));
                }
                match self.storage.licenses(&character)? {
                    Ok(list) => Response::Value(json!({
                        "characterId": character.as_str(),
                        "items": list.iter().map(|l| license_item(l, now_ms)).collect::<Vec<_>>(),
                    })),
                    Err(r) => Response::Refused(r),
                }
            }
            AdminCommand::Check { query, license } => match self.storage.license_holder(&query)? {
                Ok(Some(h)) => {
                    let licenses: Map<String, Value> = h
                        .licenses
                        .iter()
                        .filter(|l| license.as_ref().is_none_or(|id| *id == l.record.license))
                        .map(|l| {
                            let r = &l.record;
                            (
                                r.license.as_str().to_owned(),
                                json!({
                                    "label": l.label,
                                    "status": r.effective(now_ms),
                                    "valid": r.valid_at(now_ms),
                                    "expiresAt": r.expires_at_ms.map(|t| t.to_string()),
                                    "suspendedUntil": r.suspended_until_ms.map(|t| t.to_string()),
                                }),
                            )
                        })
                        .collect();
                    Response::Value(json!({
                        "characterId": h.character.as_str(),
                        "displayName": h.display_name,
                        "licenses": licenses,
                    }))
                }
                Ok(None) => refused(
                    ErrorCode::InvalidArgument,
                    "no active character has that number or ID",
                ),
                Err(r) => Response::Refused(r),
            },
            AdminCommand::BanAny {
                resource,
                operation,
                input,
            } => {
                let subject = match &input.target {
                    AnyTarget::Character(c) => BanSubject::Character(c.clone()),
                    AnyTarget::Account(a) => BanSubject::Account(a.clone()),
                    AnyTarget::Session(s) => match self.registry.account_of(s) {
                        Some(a) => BanSubject::Account(a.clone()),
                        None => {
                            return Ok(refused(
                                ErrorCode::InvalidArgument,
                                "no connected player has that session",
                            ));
                        }
                    },
                };
                let scope = resource_scope(resource, operation);
                let id = BanId::from_bits(self.ids.ban_bits());
                answer(
                    self.storage
                        .ban_any(&scope, &self.era, &input, &subject, &id, now_ms)?,
                )
            }
            AdminCommand::Rename {
                resource,
                operation,
                input,
            } => {
                let selected = self.registry.views().get(&input.character).is_some();
                let scope = resource_scope(resource, operation);
                answer(
                    self.storage
                        .rename(&scope, &self.era, &input, selected, now_ms)?,
                )
            }
            AdminCommand::ForceDelete {
                resource,
                operation,
                input,
            } => {
                let selected = self.registry.views().get(&input.character).is_some();
                let scope = resource_scope(resource, operation);
                let (a, event) = self
                    .storage
                    .force_delete(&scope, &self.era, &input, selected, now_ms)?;
                if let Some(event) = event.filter(|_| committed(&a)) {
                    self.send_identity(event);
                }
                answer(a)
            }
            AdminCommand::SetSlots {
                resource,
                operation,
                input,
            } => {
                let scope = resource_scope(resource, operation);
                answer(self.storage.set_slots(&scope, &self.era, &input, now_ms)?)
            }
            AdminCommand::DataGet {
                at,
                namespace,
                keys,
                cursor,
            } => self.account_data_get(&at, &namespace, keys, cursor.as_deref())?,
            AdminCommand::DataSet {
                at,
                resource,
                operation,
                input,
            } => match self.data_account(&at) {
                Ok(account) => match self.scope(&at, resource, operation) {
                    Ok(scope) => answer(
                        self.storage
                            .account_data_set(&scope, &self.era, &account, &input, now_ms)?,
                    ),
                    Err(r) => Response::Refused(r),
                },
                Err(r) => Response::Refused(r),
            },
        })
    }

    /// Send one `identity` event on the running job's ordered path.
    pub(super) fn send_identity(&mut self, event: IdentityEvent) {
        if let Some(sink) = self.identity.as_mut() {
            // A refused event means the job's link is gone.
            let _ = sink(vec![event]);
        }
    }

    /// The account of a session that is choosing a character or playing
    /// one: account data is read and written in both.
    fn data_account(&self, at: &At) -> Result<AccountId, crate::outcome::Refusal> {
        let s = self.registry.current(&at.session, at.generation)?;
        match s.state {
            SessionState::Selecting | SessionState::Ready { .. } => Ok(s.account.clone()),
            SessionState::Repairing { .. } => Err(super::session_checks::repairing()),
            SessionState::Loading { .. } => Err(crate::outcome::Refusal::new(
                ErrorCode::NotReady,
                "the character is still loading",
            )),
        }
    }

    /// One page of an account's namespace, as `data.get` pages a
    /// character's.
    fn account_data_get(
        &mut self,
        at: &At,
        namespace: &Namespace,
        keys: Option<Vec<DataKey>>,
        cursor: Option<&str>,
    ) -> Result<Response, Fault> {
        let account = match self.data_account(at) {
            Ok(a) => a,
            Err(r) => return Ok(Response::Refused(r)),
        };
        let listed = keys.as_ref().map_or(String::new(), |k| {
            k.iter().map(DataKey::as_str).collect::<Vec<_>>().join(",")
        });
        let binding = digest16(&format!(
            "data.getAccount\u{0}{account}\u{0}{namespace}\u{0}{listed}"
        ));
        let after = match cursor {
            None => None,
            Some(c) => match parse_key_cursor("a1-", c, &binding) {
                Some(k) => Some(k),
                None => return Ok(stale()),
            },
        };
        let entries = match self.storage.account_data_entries(
            &account,
            namespace,
            keys.as_deref(),
            after.as_ref(),
            data::PAGE + 1,
        )? {
            Ok(e) => e,
            Err(r) => return Ok(Response::Refused(r)),
        };
        let (items, more) = fit_page(&entries);
        let mut v = json!({"namespace": namespace.as_str(), "items": entries_json(items)?});
        if more && let Some(last) = items.last() {
            v["nextCursor"] = format!("a1-{}-{binding}", last.key.as_str()).into();
        }
        Ok(Response::Value(v))
    }

    /// After a committed `character.create`: its `character.created`
    /// event when this attempt made the character (a stored receipt names
    /// another, earlier ID).
    pub(super) fn created(&mut self, a: &Answer, made: &CharacterId, slot: u32) {
        let new = matches!(a, Ok(r) if r.status == crate::outcome::Status::Committed
            && r.result.as_ref().and_then(|v| v["characterId"].as_str()) == Some(made.as_str()));
        if new {
            self.send_identity(IdentityEvent::Created {
                character: made.clone(),
                slot,
            });
        }
    }
}
