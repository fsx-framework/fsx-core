// SPDX-License-Identifier: GPL-3.0-only
//! The live session registry. Owned by the executor thread, so session
//! transitions are serialized with commands. In memory only: a new process
//! epoch starts empty and players rebind.

use crate::outcome::Refusal;
use crate::projection::Projection;
use crate::roster::Roster;
use crate::storage::GroupState;
use fsx_types::{
    AccountId, CharacterId, ConnectionNonce, ErrorCode, FinalSource, Generation, SessionId,
};
use std::collections::{HashMap, HashSet, VecDeque};

/// Connection nonces remembered after their binding closes. The adapter
/// creates each nonce from at least 128 bits of secure randomness, so
/// uniqueness rests on that; this window is defense in depth that also makes
/// a close queued ahead of its own bind win. Bounded: the oldest are
/// forgotten first.
pub const RETIRED_NONCES: usize = 65_536;

/// The state transitions of one binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionState {
    /// Bound to an account; character list, creation and selection only.
    Selecting,
    /// A character was chosen for this generation; its snapshot is out and
    /// the adapter has not yet acknowledged installing it.
    Loading { character: CharacterId },
    /// The snapshot is installed and acknowledged; gameplay may proceed.
    Ready { character: CharacterId },
    /// The adapter lost the view's stream order and asked for a repair. Out
    /// of the ready indexes; gameplay and reads are `NOT_READY` until the
    /// replacement snapshot is installed. Receipts and logout still work.
    Repairing { character: CharacterId },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub id: SessionId,
    pub account: AccountId,
    pub nonce: ConnectionNonce,
    pub source: FinalSource,
    pub generation: Generation,
    pub state: SessionState,
}

#[derive(Debug, Default)]
pub struct Registry {
    sessions: HashMap<SessionId, Session>,
    by_account: HashMap<AccountId, SessionId>,
    by_nonce: HashMap<ConnectionNonce, SessionId>,
    by_source: HashMap<FinalSource, SessionId>,
    retired: HashSet<ConnectionNonce>,
    retired_order: VecDeque<ConnectionNonce>,
    /// Group views and indexes of ready characters.
    roster: Roster,
    /// Projected views of loading and ready characters.
    views: Projection,
    /// Characters whose selection ended since the executor last took them
    /// (`take_released`): their status values stop decaying.
    released: Vec<CharacterId>,
}

impl Registry {
    pub fn new() -> Registry {
        Registry::default()
    }

    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// Checks that need no storage: a nonce is used once, a source has one
    /// binding. Run before the account is looked up.
    pub fn admit(&self, nonce: &ConnectionNonce, source: FinalSource) -> Result<(), Refusal> {
        if self.by_nonce.contains_key(nonce) || self.retired.contains(nonce) {
            return Err(Refusal::new(
                ErrorCode::InvalidArgument,
                "connection nonce was already used",
            ));
        }
        if self.by_source.contains_key(&source) {
            return Err(Refusal::new(
                ErrorCode::Unavailable,
                "source still has a binding; close it first",
            ));
        }
        Ok(())
    }

    /// Bind a verified account. The first valid active binding wins: a
    /// second one is refused without evicting the incumbent.
    pub fn bind(
        &mut self,
        id: SessionId,
        account: AccountId,
        nonce: ConnectionNonce,
        source: FinalSource,
    ) -> Result<&Session, Refusal> {
        self.admit(&nonce, source)?;
        if self.by_account.contains_key(&account) {
            return Err(Refusal::new(
                ErrorCode::Unavailable,
                "account already has an active session",
            ));
        }
        if self.sessions.contains_key(&id) {
            return Err(Refusal::new(ErrorCode::Unavailable, "session ID collision"));
        }
        let session = Session {
            id: id.clone(),
            account: account.clone(),
            nonce: nonce.clone(),
            source,
            generation: Generation::ZERO,
            state: SessionState::Selecting,
        };
        self.by_account.insert(account, id.clone());
        self.by_nonce.insert(nonce, id.clone());
        self.by_source.insert(source, id.clone());
        Ok(self.sessions.entry(id).or_insert(session))
    }

    /// Close every generation of the binding with this nonce. The nonce is
    /// retired even if nothing was bound, so a bind queued behind its close
    /// is refused. Duplicate closes are harmless. Returns sessions closed.
    pub fn close(&mut self, nonce: &ConnectionNonce) -> usize {
        let closed = match self.by_nonce.remove(nonce) {
            Some(id) => match self.sessions.remove(&id) {
                Some(s) => {
                    self.by_account.remove(&s.account);
                    self.by_source.remove(&s.source);
                    self.end_view(&s.state);
                    1
                }
                None => 0,
            },
            None => 0,
        };
        self.retire(nonce.clone());
        closed
    }

    /// Close the binding of `at` if that generation is still current, as
    /// [`Registry::close`] does for its nonce. Returns sessions closed.
    pub fn close_session(&mut self, at: &crate::executor::At) -> usize {
        match self.current(&at.session, at.generation) {
            Ok(s) => {
                let nonce = s.nonce.clone();
                self.close(&nonce)
            }
            Err(_) => 0,
        }
    }

    fn retire(&mut self, nonce: ConnectionNonce) {
        if self.retired.insert(nonce.clone()) {
            self.retired_order.push_back(nonce);
            while self.retired_order.len() > RETIRED_NONCES {
                if let Some(old) = self.retired_order.pop_front() {
                    self.retired.remove(&old);
                }
            }
        }
    }

    /// Advance a current session to `state` under a new generation. At the
    /// generation limit the session must be rotated: the caller rebinds.
    pub fn advance(
        &mut self,
        id: &SessionId,
        generation: Generation,
        state: SessionState,
    ) -> Result<&Session, Refusal> {
        let session = match self.sessions.get_mut(id) {
            Some(s) if s.generation == generation => s,
            _ => return Err(stale()),
        };
        let next = session.generation.next().ok_or(Refusal::new(
            ErrorCode::StaleSession,
            "session generation exhausted; rebind",
        ))?;
        session.generation = next;
        // A view ends with its generation: duty resets.
        let old = std::mem::replace(&mut session.state, state);
        self.end_view(&old);
        match self.sessions.get(id) {
            Some(s) => Ok(s),
            None => Err(stale()),
        }
    }

    /// Drop the projected view and live group state of a generation that
    /// ended in `state`, and note the character as released.
    fn end_view(&mut self, state: &SessionState) {
        match state {
            SessionState::Ready { character } | SessionState::Repairing { character } => {
                self.roster.leave(character);
                self.views.remove(character);
                self.released.push(character.clone());
            }
            SessionState::Loading { character } => {
                self.views.remove(character);
                self.released.push(character.clone());
            }
            SessionState::Selecting => {}
        }
    }

    /// Characters whose selection ended (logout, an abandoned or replaced
    /// load, a close) since the last call, in order. A character selected
    /// again meanwhile is still listed: the caller checks its view.
    pub fn take_released(&mut self) -> Vec<CharacterId> {
        std::mem::take(&mut self.released)
    }

    /// Mark a loading generation ready, keeping its generation. `groups` is
    /// the character's durable group state, read in executor order; the
    /// view starts at revision 1, off duty.
    pub fn activate(
        &mut self,
        id: &SessionId,
        generation: Generation,
        groups: GroupState,
    ) -> Result<&Session, Refusal> {
        let session = match self.sessions.get_mut(id) {
            Some(s) if s.generation == generation => s,
            _ => return Err(stale()),
        };
        let SessionState::Loading { character } = &session.state else {
            return Err(stale());
        };
        let character = character.clone();
        self.roster.enter(&character, groups);
        session.state = SessionState::Ready { character };
        Ok(session)
    }

    /// A ready view lost its stream order: it repairs under the same
    /// generation. It leaves the ready indexes but keeps its group state and
    /// session duty. Repeating it while repairing changes nothing.
    pub fn repair(&mut self, id: &SessionId, generation: Generation) -> Result<&Session, Refusal> {
        let session = match self.sessions.get_mut(id) {
            Some(s) if s.generation == generation => s,
            _ => return Err(stale()),
        };
        match &session.state {
            SessionState::Ready { character } => {
                let character = character.clone();
                self.roster.suspend(&character);
                session.state = SessionState::Repairing { character };
            }
            SessionState::Repairing { .. } => {}
            _ => {
                return Err(Refusal::new(
                    ErrorCode::NotReady,
                    "only a ready view can be repaired",
                ));
            }
        }
        Ok(session)
    }

    /// The repair snapshot is installed: the view is ready again, with its
    /// duty and its place in the ready indexes.
    pub fn resume(&mut self, id: &SessionId, generation: Generation) -> Result<&Session, Refusal> {
        let session = match self.sessions.get_mut(id) {
            Some(s) if s.generation == generation => s,
            _ => return Err(stale()),
        };
        let SessionState::Repairing { character } = &session.state else {
            return Err(Refusal::new(
                ErrorCode::StaleSession,
                "the view is not being repaired",
            ));
        };
        let character = character.clone();
        self.roster.resume(&character);
        session.state = SessionState::Ready { character };
        Ok(session)
    }

    /// Group views and indexes of ready characters.
    pub fn roster(&self) -> &Roster {
        &self.roster
    }

    pub fn roster_mut(&mut self) -> &mut Roster {
        &mut self.roster
    }

    /// Projected views of loading and ready characters.
    pub fn views(&self) -> &Projection {
        &self.views
    }

    pub fn views_mut(&mut self) -> &mut Projection {
        &mut self.views
    }

    /// The account bound to the live session `id`, at any generation.
    pub fn account_of(&self, id: &SessionId) -> Option<&AccountId> {
        self.sessions.get(id).map(|s| &s.account)
    }

    /// The live session for `id` at exactly `generation`, else `STALE_SESSION`.
    pub fn current(&self, id: &SessionId, generation: Generation) -> Result<&Session, Refusal> {
        match self.sessions.get(id) {
            Some(s) if s.generation == generation => Ok(s),
            _ => Err(stale()),
        }
    }
}

fn stale() -> Refusal {
    Refusal::new(
        ErrorCode::StaleSession,
        "session or generation is not current",
    )
}
