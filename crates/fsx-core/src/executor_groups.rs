// SPDX-License-Identifier: GPL-3.0-only
//! Group commands on the executor.
//!
//! The three durable commands run one storage transaction each, scoped to
//! the ready character. After a commit, in executor order and before the
//! next job, the affected online character's group state is reconciled
//! with storage (a changed primary group or primary grade resets duty) and
//! its projected view is republished: a changed `job` advances the unified
//! view revision once. A retried command returns its stored receipt and
//! reconciles to the same state, so it repeats no session effect.
//!
//! Staff changes have no session: their receipts belong to the resource, and
//! an online target's view is republished with no originating caller.
//! `groups.members` pages a group's members, offline ones included, with
//! whether each has a live view.

use super::session_checks::resource_scope;
use super::{At, Command, Response, Worker, answer, committed, refused};
use crate::outcome::{Answer, Fault, Refusal};
use crate::projection::Fields;
use crate::recent::digest16;
use crate::registry::SessionState;
use crate::storage::{Actor, GroupState, MemberQuery, Membership, Scope, Storage};
use fsx_domain::groups::{GroupId, MEMBERS_PAGE};
use fsx_types::{CharacterId, ErrorCode, OperationId, ResourceName};
use serde_json::json;

impl<S: Storage> Worker<S> {
    pub(super) fn group_command(&mut self, command: Command, now: i64) -> Result<Response, Fault> {
        Ok(match command {
            Command::AssignGroup {
                at,
                resource,
                operation,
                input,
            } => {
                let scope = match self.ready_scope(&at, resource, operation) {
                    Ok(s) => s,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                let a = self.storage.assign_group(&scope, &self.era, &input, now)?;
                self.settle(&a, &at, &input.target)?;
                answer(a)
            }
            Command::RemoveGroup {
                at,
                resource,
                operation,
                input,
            } => {
                let scope = match self.ready_scope(&at, resource, operation) {
                    Ok(s) => s,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                let a = self.storage.remove_group(&scope, &self.era, &input, now)?;
                self.settle(&a, &at, &input.target)?;
                answer(a)
            }
            Command::SetPrimaryGroup {
                at,
                resource,
                operation,
                input,
            } => {
                let actor = match self.ready_character(&at) {
                    Ok(c) => c,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                let scope = Scope {
                    actor: Actor::Character(actor.clone()),
                    resource,
                    operation,
                };
                let a = self
                    .storage
                    .set_primary_group(&scope, &self.era, &input, now)?;
                self.settle(&a, &at, &actor)?;
                answer(a)
            }
            Command::SetDuty {
                at,
                enabled,
                expected_rev,
            } => match self.set_duty(&at, enabled, expected_rev)? {
                Ok((duty, rev)) => Response::Duty { duty, rev },
                Err(r) => Response::Refused(r),
            },
            Command::ListGroups { at } => match self.ready_character(&at) {
                Ok(c) => match (self.registry.roster().view(&c), self.view_rev(&c)) {
                    (Some(view), Some(rev)) => Response::Groups {
                        view: view.clone(),
                        rev,
                    },
                    _ => refused(ErrorCode::NotReady, "the character is not ready"),
                },
                Err(r) => Response::Refused(r),
            },
            Command::ManageGroupAny {
                resource,
                operation,
                input,
            } => {
                let scope = resource_scope(resource, operation);
                let a = self
                    .storage
                    .manage_group_any(&scope, &self.era, &input, now)?;
                if committed(&a) {
                    let target = input.target().clone();
                    if self.registry.roster().view(&target).is_some() {
                        let state = self.group_state(&target)?;
                        self.registry.roster_mut().reconcile(&target, state);
                    }
                    self.publish_views(std::slice::from_ref(&target), Fields::ROSTER)?;
                }
                answer(a)
            }
            Command::GroupMembers {
                at,
                group,
                name,
                cursor,
            } => self.group_members(at.as_ref(), &group, name.as_deref(), cursor.as_deref())?,
            Command::CountGroup { group, duty_only } => {
                Response::Count(self.registry.roster().count(&group, duty_only))
            }
            // Every other command is handled in `execute`.
            _ => refused(ErrorCode::Unsupported, "unknown command"),
        })
    }

    /// The character of a ready session. Group commands never run for a
    /// selecting account or a loading view.
    fn ready_character(&self, at: &At) -> Result<CharacterId, Refusal> {
        let s = self.registry.current(&at.session, at.generation)?;
        match &s.state {
            SessionState::Ready { character } => Ok(character.clone()),
            SessionState::Repairing { .. } => Err(super::session_checks::repairing()),
            _ => Err(Refusal::new(
                ErrorCode::NotReady,
                "only for a ready character",
            )),
        }
    }

    fn ready_scope(
        &self,
        at: &At,
        resource: ResourceName,
        operation: OperationId,
    ) -> Result<Scope, Refusal> {
        Ok(Scope {
            actor: Actor::Character(self.ready_character(at)?),
            resource,
            operation,
        })
    }

    /// One page of a group's members in character order. An actor must manage
    /// the group now (`POLICY_DENIED` otherwise); without a session the
    /// server has checked `groups.read_any`. The cursor binds the caller,
    /// group and name search.
    fn group_members(
        &mut self,
        at: Option<&At>,
        group: &GroupId,
        name: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<Response, Fault> {
        let who = match at {
            None => String::new(),
            Some(at) => {
                let actor = match self.ready_character(at) {
                    Ok(c) => c,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                let manages = self
                    .registry
                    .roster()
                    .view(&actor)
                    .and_then(|v| v.state.membership(group))
                    .is_some_and(Membership::boss);
                if !manages {
                    return Ok(refused(
                        ErrorCode::PolicyDenied,
                        "only a manager of the group may list its members",
                    ));
                }
                actor.as_str().to_owned()
            }
        };
        let binding = digest16(&format!(
            "groups.members\u{0}{who}\u{0}{group}\u{0}{}",
            name.unwrap_or("")
        ));
        let after = match cursor {
            None => None,
            Some(c) => match parse_member_cursor(c, &binding) {
                Some(id) => Some(id),
                None => {
                    return Ok(refused(
                        ErrorCode::StaleCursor,
                        "the cursor does not belong to this query; start a fresh listing",
                    ));
                }
            },
        };
        let query = MemberQuery {
            group,
            name,
            after: after.as_ref(),
            limit: MEMBERS_PAGE + 1,
        };
        let mut rows = match self.storage.group_members(query)? {
            Ok((_, rows)) => rows,
            Err(r) => return Ok(Response::Refused(r)),
        };
        let more = rows.len() > MEMBERS_PAGE;
        rows.truncate(MEMBERS_PAGE);
        let views = self.registry.views();
        let items: Vec<serde_json::Value> = rows
            .iter()
            .map(|m| {
                json!({
                    "characterId": m.character.as_str(),
                    "displayName": m.display_name.as_str(),
                    "grade": m.grade.get(),
                    "online": views.get(&m.character).is_some(),
                })
            })
            .collect();
        let mut v = json!({"groupId": group.as_str(), "items": items});
        if more && let Some(last) = rows.last() {
            v["nextCursor"] = format!("m1-{}-{binding}", last.character.as_str()).into();
        }
        Ok(Response::Value(v))
    }

    /// The character's durable group state, or none when groups are
    /// disabled.
    pub(super) fn group_state(&mut self, character: &CharacterId) -> Result<GroupState, Fault> {
        Ok(self.storage.group_state(character)?.unwrap_or_default())
    }

    /// After a committed receipt (new or stored), install the committed
    /// state of an online `character` and republish its view. Offline
    /// characters read storage when their next view loads.
    fn settle(&mut self, a: &Answer, origin: &At, character: &CharacterId) -> Result<(), Fault> {
        if !committed(a) {
            return Ok(());
        }
        if self.registry.roster().view(character).is_some() {
            let state = self.group_state(character)?;
            self.registry.roster_mut().reconcile(character, state);
        }
        self.publish_after(origin, std::slice::from_ref(character), Fields::ROSTER)
    }

    /// The current revision of a character's view.
    fn view_rev(&self, character: &CharacterId) -> Option<u64> {
        self.registry.views().get(character).map(|v| v.rev)
    }

    /// Duty for the ready character's primary group, guarded by the
    /// unified view revision: `NO_JOB` without a primary, `STALE_VIEW`
    /// unless `expected_rev` is current. A change advances the revision
    /// once and is published like any other view change.
    fn set_duty(
        &mut self,
        at: &At,
        enabled: bool,
        expected_rev: u64,
    ) -> Result<Result<(bool, u64), Refusal>, Fault> {
        let c = match self.ready_character(at) {
            Ok(c) => c,
            Err(r) => return Ok(Err(r)),
        };
        let (Some(view), Some(rev)) = (self.registry.roster().view(&c), self.view_rev(&c)) else {
            return Ok(Err(Refusal::new(
                ErrorCode::NotReady,
                "the character is not ready",
            )));
        };
        if view.state.job().is_none() {
            return Ok(Err(Refusal::new(ErrorCode::NoJob, "no primary job")));
        }
        if expected_rev != rev {
            return Ok(Err(Refusal::new(
                ErrorCode::StaleView,
                "the view revision is not current",
            )));
        }
        if let Err(r) = self.registry.roster_mut().set_duty(&c, enabled) {
            return Ok(Err(r));
        }
        self.publish_after(at, std::slice::from_ref(&c), Fields::JOB)?;
        let duty = self.registry.roster().view(&c).is_some_and(|v| v.duty);
        Ok(Ok((duty, self.view_rev(&c).unwrap_or(rev))))
    }
}

/// `m1-<characterId>-<binding>`: the binding is 16 hex digits, so the last
/// hyphen ends the character ID.
fn parse_member_cursor(cursor: &str, binding: &str) -> Option<CharacterId> {
    let rest = cursor.strip_prefix("m1-")?;
    let (id, bound) = rest.rsplit_once('-')?;
    (bound == binding).then_some(())?;
    CharacterId::parse(id).ok()
}
