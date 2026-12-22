// SPDX-License-Identifier: GPL-3.0-only
//! Profiles, soft deletion, lookup, the character data store, session
//! state and moderation on the executor.
//!
//! The server checks the resource's grants and filters before it submits;
//! the executor derives the actor. Creation with a profile, `setProfile`
//! and `delete` act for a selecting account; the data store, session state
//! and moderation for a ready character; `character.lookup` and
//! `moderation.check` have no actor. Durable commands are one storage
//! transaction each and answered like any durable command. A committed
//! `session.setState` publishes the actor's view; a committed `data.set`
//! sends its `character.data` event ahead of its result. `session.save`
//! writes without a receipt and never publishes.
//!
//! The world data store is resource-level: no actor, the receipt belongs to
//! the resource, and a committed `data.setShared` sends its `world.data`
//! event (a data event without a character).

use super::session_checks::resource_scope;
use super::{At, Command, Response, Worker, answer, committed, refused};
use crate::identity::{BanFilter, BanView, CheckView, DataEntry, LookupView};
use crate::outcome::Fault;
use crate::projection::Fields;
use crate::recent::digest16;
use crate::storage::{Actor, Scope, Storage};
use fsx_domain::data::{
    self, DataKey, DataValue, DataVersion, KeyPrefix, Namespace, SetData, SetShared,
};
use fsx_domain::identity::CreateCharacter;
use fsx_domain::moderation::{self, Ban, BanId, StaffIdentifier, Unban};
use fsx_domain::profile::{DeleteCharacter, Lookup, NumberKind, Profile, PublicNumber, SetProfile};
use fsx_domain::session::{SaveSession, SetSessionState};
use fsx_types::{CharacterId, ErrorCode, OperationId, ResourceName};
use serde_json::{Map, Value, json};

/// Identity extension work for the executor.
#[derive(Clone, Debug)]
pub enum IdentityCommand {
    /// `character.create` with a profile, for the selecting account.
    CreateProfiled {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: CreateCharacter,
        profile: Profile,
    },
    SetProfile {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: SetProfile,
    },
    Delete {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: DeleteCharacter,
    },
    /// Resource-level: no actor.
    Lookup {
        query: Lookup,
    },
    /// `data.get`: `character` defaults to the actor; another needs `any`
    /// (`data.read_any`). The server has checked the namespace filter.
    DataGet {
        at: At,
        character: Option<CharacterId>,
        any: bool,
        namespace: Namespace,
        keys: Option<Vec<DataKey>>,
        cursor: Option<String>,
    },
    /// `data.set` in the caller's own namespace: `character` defaults to
    /// the actor; another needs `any` (`data.write_any`).
    DataSet {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        character: Option<CharacterId>,
        any: bool,
        key: DataKey,
        value: Option<DataValue>,
        expected: DataVersion,
    },
    SessionSave {
        at: At,
        input: SaveSession,
    },
    SessionSetState {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: SetSessionState,
    },
    Ban {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: Ban,
    },
    Unban {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: Unban,
    },
    Bans {
        at: At,
        filter: BanFilter,
        cursor: Option<String>,
    },
    /// Resource-level: no actor. `tokens` are the connection's hardware
    /// token digests: a ban that stored one also refuses it.
    Check {
        identifiers: Vec<StaffIdentifier>,
        tokens: Vec<fsx_domain::admin::TokenHash>,
    },
    /// `data.getShared`, resource-level. The server has checked the namespace
    /// filter.
    SharedGet {
        namespace: Namespace,
        keys: Vec<DataKey>,
        cursor: Option<String>,
    },
    /// `data.listShared`, resource-level.
    SharedList {
        namespace: Namespace,
        prefix: KeyPrefix,
        cursor: Option<String>,
    },
    /// `data.setShared` in the caller's own world namespace.
    SharedSet {
        resource: ResourceName,
        operation: OperationId,
        key: DataKey,
        value: Option<DataValue>,
        expected: DataVersion,
    },
}

impl IdentityCommand {
    pub fn mutates(&self) -> bool {
        !matches!(
            self,
            IdentityCommand::Lookup { .. }
                | IdentityCommand::DataGet { .. }
                | IdentityCommand::Bans { .. }
                | IdentityCommand::Check { .. }
                | IdentityCommand::SharedGet { .. }
                | IdentityCommand::SharedList { .. }
        )
    }

    /// A static name for the command's kind, for bounded diagnostics.
    pub fn label(&self) -> &'static str {
        match self {
            IdentityCommand::CreateProfiled { .. } => "character.create",
            IdentityCommand::SetProfile { .. } => "character.setProfile",
            IdentityCommand::Delete { .. } => "character.delete",
            IdentityCommand::Lookup { .. } => "character.lookup",
            IdentityCommand::DataGet { .. } => "data.get",
            IdentityCommand::DataSet { .. } => "data.set",
            IdentityCommand::SessionSave { .. } => "session.save",
            IdentityCommand::SessionSetState { .. } => "session.setState",
            IdentityCommand::Ban { .. } => "moderation.ban",
            IdentityCommand::Unban { .. } => "moderation.unban",
            IdentityCommand::Bans { .. } => "moderation.bans",
            IdentityCommand::Check { .. } => "moderation.check",
            IdentityCommand::SharedGet { .. } => "data.getShared",
            IdentityCommand::SharedList { .. } => "data.listShared",
            IdentityCommand::SharedSet { .. } => "data.setShared",
        }
    }
}

impl From<IdentityCommand> for Command {
    fn from(c: IdentityCommand) -> Command {
        Command::Identity(Box::new(c))
    }
}

fn numbers_json(numbers: &[(NumberKind, PublicNumber)]) -> Value {
    Value::Object(
        numbers
            .iter()
            .map(|(k, v)| (k.as_str().to_owned(), Value::String(v.as_str().to_owned())))
            .collect::<Map<String, Value>>(),
    )
}

/// `character.lookup`'s value.
pub fn lookup_value(v: &LookupView) -> Value {
    json!({
        "characterId": v.character.as_str(),
        "displayName": v.display_name.as_str(),
        "numbers": numbers_json(&v.numbers),
    })
}

/// One ban of `moderation.bans`.
pub fn ban_value(b: &BanView) -> Value {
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

/// `moderation.check`'s value: `banId`, `reason` and `until` (`null`:
/// permanent) only while banned.
pub fn check_value(c: &CheckView) -> Value {
    let mut v = json!({
        "banned": c.ban.is_some(),
        "staff": c.staff.iter().map(|r| r.as_str()).collect::<Vec<_>>(),
    });
    if let Some(b) = &c.ban {
        v["banId"] = b.ban.as_str().into();
        v["reason"] = b.reason.clone().into();
        v["until"] = b.until_ms.map(|t| t.to_string()).into();
    }
    v
}

/// `d1-<lastKey>-<binding>`: the binding is 16 hex digits, the key never
/// holds a character outside `a-z 0-9 . _ -`.
fn parse_data_cursor(cursor: &str, binding: &str) -> Option<DataKey> {
    parse_key_cursor("d1-", cursor, binding)
}

/// `<tag><lastKey>-<binding>`, the tag naming the query kind.
pub(super) fn parse_key_cursor(tag: &str, cursor: &str, binding: &str) -> Option<DataKey> {
    let rest = cursor.strip_prefix(tag)?;
    let (key, bound) = rest.rsplit_once('-')?;
    (bound == binding).then_some(())?;
    DataKey::parse(key).ok()
}

/// At most [`data::PAGE`] entries and [`data::PAGE_BYTES`] of values, at
/// least one: the entries that fit, and whether any are left.
pub(super) fn fit_page(entries: &[DataEntry]) -> (&[DataEntry], bool) {
    let mut bytes = 0usize;
    let mut n = 0;
    for e in entries {
        let fits =
            n < data::PAGE && (n == 0 || bytes.saturating_add(e.value.len()) <= data::PAGE_BYTES);
        if !fits {
            break;
        }
        bytes = bytes.saturating_add(e.value.len());
        n += 1;
    }
    (&entries[..n], n < entries.len())
}

/// Stored entries as `{ key, value, version }`.
pub(super) fn entries_json(entries: &[DataEntry]) -> Result<Vec<Value>, Fault> {
    entries
        .iter()
        .map(|e| {
            let value = serde_json::from_str::<Value>(&e.value)
                .map_err(|_| Fault::Integrity("stored data is not valid JSON".into()))?;
            Ok(json!({
                "key": e.key.as_str(),
                "value": value,
                "version": e.version.to_string(),
            }))
        })
        .collect()
}

/// `b1-<createdAtMs>-<banId>-<binding>`.
fn parse_ban_cursor(cursor: &str, binding: &str) -> Option<(i64, BanId)> {
    let rest = cursor.strip_prefix("b1-")?;
    let (head, bound) = rest.rsplit_once('-')?;
    (bound == binding).then_some(())?;
    let (created, ban) = head.split_once('-')?;
    let created = fsx_types::num::parse_decimal("time", created, i64::MAX as u64).ok()?;
    Some((i64::try_from(created).ok()?, BanId::parse(ban).ok()?))
}

pub(super) fn stale() -> Response {
    refused(
        ErrorCode::StaleCursor,
        "the cursor does not belong to this query; start a fresh listing",
    )
}

impl<S: Storage> Worker<S> {
    pub(super) fn identity_command(
        &mut self,
        command: IdentityCommand,
        now: i64,
    ) -> Result<Response, Fault> {
        let now_ms = self.clock.now_ms();
        Ok(match command {
            IdentityCommand::CreateProfiled {
                at,
                resource,
                operation,
                input,
                profile,
            } => match self
                .selecting(&at)
                .and_then(|_| self.scope(&at, resource, operation))
            {
                Ok(scope) => {
                    let id = self.ids.character();
                    let a = self
                        .storage
                        .create_with_profile(&scope, &self.era, &input, &profile, &id, now)?;
                    self.created(&a, &id, input.slot.get());
                    answer(a)
                }
                Err(r) => Response::Refused(r),
            },
            IdentityCommand::SetProfile {
                at,
                resource,
                operation,
                input,
            } => match self
                .selecting(&at)
                .and_then(|_| self.scope(&at, resource, operation))
            {
                Ok(scope) => answer(self.storage.set_profile(&scope, &self.era, &input, now)?),
                Err(r) => Response::Refused(r),
            },
            IdentityCommand::Delete {
                at,
                resource,
                operation,
                input,
            } => match self
                .selecting(&at)
                .and_then(|_| self.scope(&at, resource, operation))
            {
                Ok(scope) => {
                    // A character with a view is selected or loading.
                    let selected = self.registry.views().get(&input.character).is_some();
                    // Active before and committed now: this attempt deleted
                    // it, so its `character.deleted` event goes out once.
                    let active = self.storage.active_character(&input.character)?;
                    let a = self
                        .storage
                        .delete_character(&scope, &self.era, &input, selected, now)?;
                    if active && committed(&a) {
                        self.send_identity(crate::admin::IdentityEvent::Deleted {
                            character: input.character.clone(),
                            hidden: false,
                        });
                    }
                    answer(a)
                }
                Err(r) => Response::Refused(r),
            },
            IdentityCommand::Lookup { query } => match self.storage.lookup(&query)? {
                Ok(Some(v)) => Response::Value(lookup_value(&v)),
                Ok(None) => refused(
                    ErrorCode::InvalidArgument,
                    "no active character has that number or ID",
                ),
                Err(r) => Response::Refused(r),
            },
            IdentityCommand::DataGet {
                at,
                character,
                any,
                namespace,
                keys,
                cursor,
            } => self.data_get(&at, character, any, &namespace, keys, cursor.as_deref())?,
            IdentityCommand::DataSet {
                at,
                resource,
                operation,
                character,
                any,
                key,
                value,
                expected,
            } => {
                let actor = match self.ready(&at) {
                    Ok(c) => c,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                let target = character.unwrap_or_else(|| actor.clone());
                if target != actor && !any {
                    return Ok(refused(
                        ErrorCode::Forbidden,
                        "writing another character's data needs data.write_any",
                    ));
                }
                let input = SetData {
                    character: target,
                    namespace: resource.clone(),
                    key,
                    value,
                    expected,
                };
                let scope = Scope {
                    actor: Actor::Character(actor),
                    resource,
                    operation,
                };
                let (a, event) = self.storage.data_set(&scope, &self.era, &input, now_ms)?;
                if let Some(event) = event.filter(|_| committed(&a))
                    && let Some(sink) = self.data.as_mut()
                {
                    // A refused event means the job's link is gone.
                    let _ = sink(vec![event]);
                }
                answer(a)
            }
            IdentityCommand::SessionSave { at, input } => match self.ready(&at) {
                Ok(actor) => {
                    // Saved without a notice: the view shows it from its
                    // next change, whatever that change is.
                    self.mark_pending(&actor, Fields::SESSION);
                    match self.storage.session_save(&actor, &input, now_ms)? {
                        Ok(at_ms) => Response::Value(json!({"updatedAt": at_ms.to_string()})),
                        Err(r) => Response::Refused(r),
                    }
                }
                Err(r) => Response::Refused(r),
            },
            IdentityCommand::SessionSetState {
                at,
                resource,
                operation,
                input,
            } => match self.ready(&at) {
                Ok(actor) => {
                    let scope = Scope {
                        actor: Actor::Character(actor.clone()),
                        resource,
                        operation,
                    };
                    let a = self
                        .storage
                        .session_set_state(&scope, &self.era, &input, now_ms)?;
                    if committed(&a) {
                        self.publish_after(&at, &[actor], Fields::SESSION)?;
                    }
                    answer(a)
                }
                Err(r) => Response::Refused(r),
            },
            IdentityCommand::Ban {
                at,
                resource,
                operation,
                input,
            } => match self.ready(&at) {
                Ok(actor) => {
                    let scope = Scope {
                        actor: Actor::Character(actor),
                        resource,
                        operation,
                    };
                    let id = BanId::from_bits(self.ids.ban_bits());
                    answer(self.storage.ban(&scope, &self.era, &input, &id, now_ms)?)
                }
                Err(r) => Response::Refused(r),
            },
            IdentityCommand::Unban {
                at,
                resource,
                operation,
                input,
            } => match self.ready(&at) {
                Ok(actor) => {
                    let scope = Scope {
                        actor: Actor::Character(actor),
                        resource,
                        operation,
                    };
                    answer(self.storage.unban(&scope, &self.era, &input, now_ms)?)
                }
                Err(r) => Response::Refused(r),
            },
            IdentityCommand::Bans { at, filter, cursor } => {
                if let Err(r) = self.ready(&at) {
                    return Ok(Response::Refused(r));
                }
                self.bans(filter, cursor.as_deref(), now_ms)?
            }
            IdentityCommand::Check {
                identifiers,
                tokens,
            } => match self.storage.moderation_check(&identifiers, now_ms)? {
                Ok(mut c) => {
                    // The account's own ban first; then a ban that stored
                    // one of the presented tokens.
                    let mut via = c.ban.is_some().then_some("account");
                    if c.ban.is_none() && !tokens.is_empty() {
                        c.ban = self.storage.token_ban(&tokens, now_ms)?;
                        via = c.ban.is_some().then_some("token");
                    }
                    let mut v = check_value(&c);
                    if let Some(via) = via {
                        v["via"] = via.into();
                    }
                    Response::Value(v)
                }
                Err(r) => Response::Refused(r),
            },
            IdentityCommand::SharedGet {
                namespace,
                keys,
                cursor,
            } => self.shared_get(&namespace, &keys, cursor.as_deref())?,
            IdentityCommand::SharedList {
                namespace,
                prefix,
                cursor,
            } => self.shared_list(&namespace, &prefix, cursor.as_deref())?,
            IdentityCommand::SharedSet {
                resource,
                operation,
                key,
                value,
                expected,
            } => {
                let input = SetShared {
                    namespace: resource.clone(),
                    key,
                    value,
                    expected,
                };
                let scope = resource_scope(resource, operation);
                let (a, event) = self.storage.shared_set(&scope, &self.era, &input, now_ms)?;
                if let Some(event) = event.filter(|_| committed(&a))
                    && let Some(sink) = self.data.as_mut()
                {
                    // A refused event means the job's link is gone.
                    let _ = sink(vec![event]);
                }
                answer(a)
            }
        })
    }

    /// One page of named keys of a world namespace, as `data.get` pages a
    /// character's.
    fn shared_get(
        &mut self,
        namespace: &Namespace,
        keys: &[DataKey],
        cursor: Option<&str>,
    ) -> Result<Response, Fault> {
        let listed: Vec<&str> = keys.iter().map(DataKey::as_str).collect();
        let binding = digest16(&format!(
            "data.getShared\u{0}{namespace}\u{0}{}",
            listed.join(",")
        ));
        let after = match cursor {
            None => None,
            Some(c) => match parse_key_cursor("s1-", c, &binding) {
                Some(k) => Some(k),
                None => return Ok(stale()),
            },
        };
        let entries =
            match self
                .storage
                .shared_entries(namespace, keys, after.as_ref(), data::PAGE + 1)?
            {
                Ok(e) => e,
                Err(r) => return Ok(Response::Refused(r)),
            };
        let (page, more) = fit_page(&entries);
        let mut v = json!({"namespace": namespace.as_str(), "items": entries_json(page)?});
        if more && let Some(last) = page.last() {
            v["nextCursor"] = format!("s1-{}-{binding}", last.key.as_str()).into();
        }
        Ok(Response::Value(v))
    }

    /// One page of a world namespace's keys with their versions and sizes,
    /// in key order.
    fn shared_list(
        &mut self,
        namespace: &Namespace,
        prefix: &KeyPrefix,
        cursor: Option<&str>,
    ) -> Result<Response, Fault> {
        let binding = digest16(&format!(
            "data.listShared\u{0}{namespace}\u{0}{}",
            prefix.as_str()
        ));
        let after = match cursor {
            None => None,
            Some(c) => match parse_key_cursor("l1-", c, &binding) {
                Some(k) => Some(k),
                None => return Ok(stale()),
            },
        };
        let mut keys = match self.storage.shared_keys(
            namespace,
            prefix,
            after.as_ref(),
            data::LIST_PAGE + 1,
        )? {
            Ok(k) => k,
            Err(r) => return Ok(Response::Refused(r)),
        };
        let more = keys.len() > data::LIST_PAGE;
        keys.truncate(data::LIST_PAGE);
        let items: Vec<Value> = keys
            .iter()
            .map(|k| {
                json!({"key": k.key.as_str(), "version": k.version.to_string(), "size": k.size})
            })
            .collect();
        let mut v = json!({"namespace": namespace.as_str(), "items": items});
        if more && let Some(last) = keys.last() {
            v["nextCursor"] = format!("l1-{}-{binding}", last.key.as_str()).into();
        }
        Ok(Response::Value(v))
    }

    /// One page of a namespace: at most [`data::PAGE`] keys and
    /// [`data::PAGE_BYTES`] of values, at least one key.
    fn data_get(
        &mut self,
        at: &At,
        character: Option<CharacterId>,
        any: bool,
        namespace: &Namespace,
        keys: Option<Vec<DataKey>>,
        cursor: Option<&str>,
    ) -> Result<Response, Fault> {
        let actor = match self.ready(at) {
            Ok(c) => c,
            Err(r) => return Ok(Response::Refused(r)),
        };
        let target = character.unwrap_or_else(|| actor.clone());
        if target != actor {
            if !any {
                return Ok(refused(
                    ErrorCode::Forbidden,
                    "reading another character's data needs data.read_any",
                ));
            }
            if !self.storage.active_character(&target)? {
                return Ok(refused(
                    ErrorCode::InvalidArgument,
                    "characterId is not an active character",
                ));
            }
        }
        let listed = keys.as_ref().map_or(String::new(), |k| {
            k.iter().map(DataKey::as_str).collect::<Vec<_>>().join(",")
        });
        let binding = digest16(&format!(
            "data.get\u{0}{actor}\u{0}{target}\u{0}{namespace}\u{0}{listed}"
        ));
        let after = match cursor {
            None => None,
            Some(c) => match parse_data_cursor(c, &binding) {
                Some(k) => Some(k),
                None => return Ok(stale()),
            },
        };
        let entries = match self.storage.data_entries(
            &target,
            namespace,
            keys.as_deref(),
            after.as_ref(),
            data::PAGE + 1,
        )? {
            Ok(e) => e,
            Err(r) => return Ok(Response::Refused(r)),
        };
        let (items, more) = fit_page(&entries);
        let mut v = json!({
            "characterId": target.as_str(),
            "namespace": namespace.as_str(),
            "items": entries_json(items)?,
        });
        if more && let Some(last) = items.last() {
            v["nextCursor"] = format!("d1-{}-{binding}", last.key.as_str()).into();
        }
        Ok(Response::Value(v))
    }

    /// One page of bans, newest first.
    fn bans(
        &mut self,
        filter: BanFilter,
        cursor: Option<&str>,
        now_ms: i64,
    ) -> Result<Response, Fault> {
        let binding = digest16(&format!("moderation.bans\u{0}{filter:?}"));
        let after = match cursor {
            None => None,
            Some(c) => match parse_ban_cursor(c, &binding) {
                Some(a) => Some(a),
                None => return Ok(stale()),
            },
        };
        let page = moderation::PAGE;
        let mut items = match self.storage.bans_page(
            filter,
            after.as_ref().map(|(t, b)| (*t, b)),
            page + 1,
            now_ms,
        )? {
            Ok(i) => i,
            Err(r) => return Ok(Response::Refused(r)),
        };
        let more = items.len() > page;
        items.truncate(page);
        let mut v = json!({"items": items.iter().map(ban_value).collect::<Vec<_>>()});
        if more && let Some(last) = items.last() {
            v["nextCursor"] =
                format!("b1-{}-{}-{binding}", last.created_at_ms, last.ban.as_str()).into();
        }
        Ok(Response::Value(v))
    }
}
