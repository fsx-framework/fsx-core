// SPDX-License-Identifier: GPL-3.0-only
//! Projected views on the executor.
//!
//! A selection builds its view at revision 1 in executor order and returns
//! it as the snapshot. Activation rereads the view's sources and publishes
//! anything that changed while the adapter installed it. After any command
//! commits, [`Worker::publish_after`] rereads the fields that command may
//! have changed in the affected views from authoritative state and
//! publishes one atomic batch through the running job's ordered path,
//! ahead of the job's result. Repairs and fresh reads are answered here
//! too, so they are ordered against every commit; a fresh read rereads its
//! one field and any pending one.

use super::{At, Command, Response, Worker, refused};
use crate::outcome::Fault;
use crate::projection::{
    self, ACCOUNTS, BALANCE, Batch, Fields, GROUPS, INVENTORY, JOB, LICENSES, PRIMARIES, PROFILE,
    Requires, SESSION, STATUS, View,
};
use crate::registry::SessionState;
use crate::storage::{CharacterSummary, GroupState, Storage};
use fsx_types::{CharacterId, ErrorCode};
use serde_json::{Map, Value};

impl<S: Storage> Worker<S> {
    /// The hook for every committed mutation.
    ///
    /// Reread `fields` of the views of `affected` characters that have one
    /// (loading or ready; offline characters have none) from authoritative
    /// state, with any fields a view holds pending, in executor order and
    /// before the next job. `fields` names what the commit may have
    /// changed; every other field keeps its installed value, which is
    /// current because every write to its source names it here or marks it
    /// pending. Each view whose values changed advances one revision. The
    /// updates go out as one atomic `changes` batch, in `affected` order,
    /// ahead of this job's result. If the view of `origin` changed, the
    /// result carries `requires` with its new revision. A retried command
    /// that returns its stored receipt changes no value, so it publishes
    /// nothing.
    ///
    /// Call it after a commit, with the actor's own character first, for
    /// example `self.publish_after(&at, &[buyer], Fields::MONEY |
    /// Fields::INVENTORY)?` after a purchase. [`Fields::ALL`] is always
    /// correct; a narrower set only saves rereads.
    pub(crate) fn publish_after(
        &mut self,
        origin: &At,
        affected: &[CharacterId],
        fields: Fields,
    ) -> Result<(), Fault> {
        self.refresh(Some(origin), affected, fields)
    }

    /// Reread and publish `fields` of the views of `affected` with no
    /// originating caller: a timer's job, such as payroll, answers no
    /// request.
    pub(super) fn publish_views(
        &mut self,
        affected: &[CharacterId],
        fields: Fields,
    ) -> Result<(), Fault> {
        self.refresh(None, affected, fields)
    }

    /// A write changed `fields` of `character` without publishing them,
    /// such as `session.save`: its view, if any, rereads them at its next
    /// refresh, whatever that refresh is for.
    pub(super) fn mark_pending(&mut self, character: &CharacterId, fields: Fields) {
        if let Some(view) = self.registry.views_mut().get_mut(character) {
            view.pending = view.pending | fields;
        }
    }

    /// [`Worker::publish_after`] with an optional origin.
    fn refresh(
        &mut self,
        origin: Option<&At>,
        affected: &[CharacterId],
        fields: Fields,
    ) -> Result<(), Fault> {
        let started = self.shared.timings.on().then(std::time::Instant::now);
        let (mut views, mut reads) = (0u64, 0u64);
        let mut batch = Batch::new();
        for (i, character) in affected.iter().enumerate() {
            if affected[..i].contains(character) {
                continue;
            }
            let Some(keys) = self.registry.views().get(character).map(|v| {
                let wanted = fields | v.pending;
                v.fields
                    .keys()
                    .filter(|k| wanted.has(k))
                    .cloned()
                    .collect::<Vec<_>>()
            }) else {
                continue;
            };
            views += 1;
            reads += keys.iter().filter(|k| k.as_str() != PROFILE).count() as u64;
            let next = self.current_fields(character, &keys)?;
            let Some(view) = self.registry.views_mut().get_mut(character) else {
                continue;
            };
            view.pending = Fields::NONE;
            let update = view.advance(&next);
            if cfg!(debug_assertions) {
                self.check_complete(character);
            }
            let Some(update) = update else {
                continue;
            };
            if origin
                .is_some_and(|o| o.session == update.session && o.generation == update.generation)
            {
                self.requires = Some(Requires {
                    session: update.session.clone(),
                    generation: update.generation,
                    rev: update.rev,
                });
            }
            batch.push(update);
        }
        if let Some(started) = started {
            let updates = batch.len() as u64;
            self.shared
                .timings
                .refresh(views, reads, updates, started.elapsed());
        }
        if !batch.is_empty()
            && let Some(sink) = self.sink.as_mut()
        {
            // A refused batch means the job's link is gone, and its
            // bindings are closed with it: no view of it survives.
            let _ = sink(batch);
        }
        Ok(())
    }

    /// Debug builds only: a refreshed view must equal a complete rebuild
    /// from authoritative state, exactly as the full refresh it replaced
    /// left it. Panics (stopping the executor) on any difference, naming
    /// the field. A storage fault here skips the check; the real refresh
    /// already read what it needed.
    fn check_complete(&mut self, character: &CharacterId) {
        let Some(keys) = self
            .registry
            .views()
            .get(character)
            .map(|v| v.fields.keys().cloned().collect::<Vec<_>>())
        else {
            return;
        };
        let Ok(full) = self.current_fields(character, &keys) else {
            return;
        };
        let Some(view) = self.registry.views().get(character) else {
            return;
        };
        for (field, value) in &full {
            let installed = view.fields.get(field);
            assert!(
                installed == Some(value),
                "incremental projection diverged from a full rebuild in `{field}`: \
                 installed {installed:?}, authoritative {value:?}"
            );
        }
    }

    /// Every projected field of a character being selected, read now.
    /// Fields of disabled modules are left out of the view.
    fn first_fields(&mut self, summary: &CharacterSummary) -> Result<Map<String, Value>, Fault> {
        let mut fields = Map::new();
        let details = self.storage.profile_details(&summary.id)?;
        fields.insert(PROFILE.into(), projection::profile(summary, &details));
        if let Ok(state) = self.storage.group_state(&summary.id)? {
            fields.insert(JOB.into(), projection::job(&state, false));
            fields.insert(GROUPS.into(), projection::groups(&state));
            if self.storage.projects_primaries() {
                fields.insert(PRIMARIES.into(), projection::primaries(&state));
            }
        }
        if let Ok(wallet) = self.storage.balance(&summary.id)? {
            fields.insert(BALANCE.into(), projection::balance(&wallet));
        }
        if let Ok(bag) = self.storage.bag_summary(&summary.id)? {
            fields.insert(INVENTORY.into(), projection::inventory(&bag));
        }
        if let Ok(values) = self.storage.status_values(&summary.id)? {
            fields.insert(STATUS.into(), projection::status(&values));
        }
        if let Ok(session) = self.storage.session_view(&summary.id)? {
            fields.insert(SESSION.into(), projection::session(&session));
        }
        if let Ok(balances) = self.storage.accounts(&summary.id)? {
            fields.insert(ACCOUNTS.into(), projection::accounts(&balances));
        }
        if let Ok(list) = self.storage.licenses(&summary.id)? {
            fields.insert(LICENSES.into(), projection::licenses(&list));
        }
        Ok(fields)
    }

    /// Current values of a view's fields. A ready character's job and
    /// memberships come from the roster, the job with its session duty; a
    /// loading one has no duty yet. The profile is fixed for the generation.
    fn current_fields(
        &mut self,
        character: &CharacterId,
        keys: &[String],
    ) -> Result<Map<String, Value>, Fault> {
        let mut next = Map::new();
        for key in keys {
            let value = match key.as_str() {
                JOB => match self.registry.roster().view(character) {
                    Some(v) => projection::job(&v.state, v.duty),
                    None => match self.storage.group_state(character)? {
                        Ok(state) => projection::job(&state, false),
                        Err(_) => continue,
                    },
                },
                GROUPS => match self.registry.roster().view(character) {
                    Some(v) => projection::groups(&v.state),
                    None => match self.storage.group_state(character)? {
                        Ok(state) => projection::groups(&state),
                        Err(_) => continue,
                    },
                },
                PRIMARIES => match self.registry.roster().view(character) {
                    Some(v) => projection::primaries(&v.state),
                    None => match self.storage.group_state(character)? {
                        Ok(state) => projection::primaries(&state),
                        Err(_) => continue,
                    },
                },
                BALANCE => match self.storage.balance(character)? {
                    Ok(wallet) => projection::balance(&wallet),
                    Err(_) => continue,
                },
                INVENTORY => match self.storage.bag_summary(character)? {
                    Ok(bag) => projection::inventory(&bag),
                    Err(_) => continue,
                },
                // Stored values only: decay alone never changes the field.
                STATUS => match self.storage.status_values(character)? {
                    Ok(values) => projection::status(&values),
                    Err(_) => continue,
                },
                // The stored state: a save shows from the next change of
                // the view.
                SESSION => match self.storage.session_view(character)? {
                    Ok(session) => projection::session(&session),
                    Err(_) => continue,
                },
                ACCOUNTS => match self.storage.accounts(character)? {
                    Ok(balances) => projection::accounts(&balances),
                    Err(_) => continue,
                },
                LICENSES => match self.storage.licenses(character)? {
                    Ok(list) => projection::licenses(&list),
                    Err(_) => continue,
                },
                _ => continue,
            };
            next.insert(key.clone(), value);
        }
        Ok(next)
    }

    /// `character.select` after its checks: resume the character's status
    /// decay, advance the generation into loading and return the new
    /// view's revision 1 snapshot, which shows the resumed values.
    pub(super) fn open_view(
        &mut self,
        at: &At,
        summary: &CharacterSummary,
    ) -> Result<Response, Fault> {
        let character = &summary.id;
        // Already selected by a load this one replaces: decay keeps running.
        let was_selected = self.registry.views().get(character).is_some();
        self.select_status(character)?;
        let loading = SessionState::Loading {
            character: character.clone(),
        };
        let (session, generation) = match self.registry.advance(&at.session, at.generation, loading)
        {
            Ok(s) => (s.id.clone(), s.generation),
            Err(r) => {
                if !was_selected {
                    // Nothing was selected: decay and playtime stop again.
                    let now_ms = self.clock.now_ms();
                    self.storage.status_release(character, now_ms)?;
                    self.storage.playtime_release(character, now_ms)?;
                }
                return Ok(Response::Refused(r));
            }
        };
        let is_new = self.storage.mark_loaded(character)?;
        let fields = self.first_fields(summary)?;
        let view = View::new(session, generation, fields);
        let response = Response::Snapshot {
            session: view.session.clone(),
            generation: view.generation,
            view: view.snapshot(),
            is_new,
        };
        self.registry.views_mut().insert(character.clone(), view);
        // A replaced load of another character stops its decay; this one,
        // with its view in place again, keeps running.
        self.settle_released()?;
        Ok(response)
    }

    /// The adapter installed a loading generation's snapshot: hydrate its
    /// group state in executor order, mark it ready, and publish anything
    /// that changed since the snapshot was built.
    pub(super) fn activate(&mut self, at: &At) -> Result<Response, Fault> {
        let loading = match self.registry.current(&at.session, at.generation) {
            Ok(s) => match &s.state {
                SessionState::Loading { character } => Some(character.clone()),
                _ => None,
            },
            Err(_) => None,
        };
        let groups = match &loading {
            Some(character) => self.group_state(character)?,
            None => GroupState::default(),
        };
        let generation = match self.registry.activate(&at.session, at.generation, groups) {
            Ok(s) => s.generation,
            Err(r) => return Ok(Response::Refused(r)),
        };
        if let Some(character) = loading {
            self.refresh(None, &[character], Fields::ALL)?;
        }
        Ok(Response::Activated { generation })
    }

    /// Repairs, their completion, and fresh reads.
    pub(super) fn view_command(&mut self, command: Command) -> Result<Response, Fault> {
        Ok(match command {
            Command::Repair { at } => {
                let character = match self.registry.repair(&at.session, at.generation) {
                    Ok(s) => match &s.state {
                        SessionState::Repairing { character } => character.clone(),
                        _ => return Ok(refused(ErrorCode::NotReady, "the view is not ready")),
                    },
                    Err(r) => return Ok(Response::Refused(r)),
                };
                match self.registry.views().get(&character) {
                    Some(v) => Response::Resync {
                        session: v.session.clone(),
                        generation: v.generation,
                        rev: v.rev,
                        view: v.snapshot(),
                    },
                    None => refused(ErrorCode::NotReady, "the character has no view"),
                }
            }
            Command::Resume { at } => match self.registry.resume(&at.session, at.generation) {
                Ok(s) => Response::Resumed {
                    generation: s.generation,
                },
                Err(r) => Response::Refused(r),
            },
            Command::ReadFresh { at, field } => {
                let character = match self.ready(&at) {
                    Ok(c) => c,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                let projected = self
                    .registry
                    .views()
                    .get(&character)
                    .is_some_and(|v| v.fields.contains_key(&field));
                if !projected {
                    return Ok(refused(
                        ErrorCode::Unsupported,
                        "the field is not in this view",
                    ));
                }
                // Reread the field's source, and any pending one: the value
                // and revision are current as of every earlier commit, and
                // every other field already is. Whatever changed is published
                // first, as for a commit.
                let wanted = Fields::source_of(&field);
                self.publish_after(&at, std::slice::from_ref(&character), wanted)?;
                match self.registry.views().get(&character) {
                    Some(v) => Response::Fresh {
                        value: v.fields.get(&field).cloned().unwrap_or(Value::Null),
                        rev: v.rev,
                    },
                    None => refused(ErrorCode::NotReady, "the character has no view"),
                }
            }
            _ => refused(ErrorCode::Unsupported, "unknown command"),
        })
    }
}
