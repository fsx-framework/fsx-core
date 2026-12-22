// SPDX-License-Identifier: GPL-3.0-only
//! View changes and repair on the link.
//!
//! A job's change batch arrives on the link's ordered channel ahead of the
//! job's result and goes out as one `changes` frame. A batch that cannot be
//! queued whole (outbound limit, frame limit) ends the link, which fences
//! every binding made over it: no projection update is ever shed silently.
//!
//! `repair` marks a ready view repairing in executor order and returns its
//! full snapshot at its current revision: from then until the view is
//! ready again the core answers that session's gameplay and reads with
//! `NOT_READY`, and the view is out of the ready counts. The snapshot echoes
//! the repair's sync ID, which uses the `r` prefix so it can never equal a
//! select's (a request ID). The repair request answers `{"rev"}` right after
//! its snapshot. The adapter then acknowledges the installed view with
//! `installed`; the link checks it against the outstanding repair and answers
//! it itself, once the executor has made the view ready again (no selection
//! result follows). One repair per view is outstanding at a time. A snapshot
//! the adapter never acknowledges within the repair limit
//! (`limits.repair_ms`: 5 s) closes that session on the never-refused fence
//! lane; the adapter rebinds the player.

use super::admit::SMALL_FRAME;
use super::{End, Flight, Link};
use crate::calls::response_value;
use crate::log;
use crate::wire::Req;
use fsx_core::executor::{At, Command, Lane, Response};
use fsx_core::outcome::Refusal;
use fsx_core::projection::Batch;
use fsx_types::{ErrorCode, Generation, RequestId, SessionId};
use serde_json::json;
use std::time::{Duration, Instant};

/// Whether a sync ID names a repair (`r` and a decimal), not a selection.
pub fn is_repair(sync: &str) -> bool {
    sync.strip_prefix('r').is_some_and(|n| {
        !n.is_empty()
            && n.len() <= 19
            && !n.starts_with('0')
            && n.bytes().all(|b| b.is_ascii_digit())
    })
}

/// One repair, from its request to the adapter's `installed`.
pub struct Repair {
    request: RequestId,
    at: At,
    /// The snapshot's revision once it is out.
    rev: Option<u64>,
    deadline: Instant,
}

impl Link {
    /// Queue one batch of request `id` as one `changes` frame.
    pub(super) fn changes(&mut self, id: &RequestId, batch: &Batch) -> Result<(), End> {
        if batch.is_empty() {
            return Ok(());
        }
        let frame = self.out.changes(batch);
        self.send_for(id, frame)
    }

    fn repair_limit(&self) -> Duration {
        Duration::from_millis(self.ctx.cfg.limits.repair_ms)
    }

    /// `repair`: a full snapshot of the view at its current revision.
    pub(super) fn repair(
        &mut self,
        req: &Req,
        size: usize,
        session: SessionId,
        generation: Generation,
        sync: String,
    ) -> Result<(), End> {
        if !is_repair(&sync) {
            return self.reply_now(req, Err(invalid_sync()));
        }
        if self.repairs.contains_key(&sync)
            || self.repairs.values().any(|r| r.at.session == session)
        {
            return self.reply_now(
                req,
                Err(Refusal::new(
                    ErrorCode::Overloaded,
                    "a repair is already outstanding for this view",
                )),
            );
        }
        // Its snapshot and its result.
        let charge = match self
            .budget
            .admit_control(size, 2 * SMALL_FRAME, self.queued())
        {
            Ok(c) => c,
            Err(r) => return self.reject(req, r, None),
        };
        let at = At {
            session,
            generation,
        };
        self.repairs.insert(
            sync,
            Repair {
                request: req.id,
                at: at.clone(),
                rev: None,
                deadline: Instant::now() + self.repair_limit(),
            },
        );
        let flight = Flight {
            resource: None,
            nonce: None,
            charge,
        };
        self.submit(
            req,
            Command::Repair { at },
            Lane::Control,
            super::frames::fresh(),
            flight,
        )
    }

    /// The sync ID of the repair whose request this result answers.
    pub(super) fn repair_of(&self, id: &RequestId) -> Option<String> {
        self.repairs
            .iter()
            .find(|(_, r)| r.request == *id && r.rev.is_none())
            .map(|(sync, _)| sync.clone())
    }

    /// The executor answered a repair: send its snapshot, then its result.
    pub(super) fn repair_result(
        &mut self,
        id: RequestId,
        sync: &str,
        response: Response,
    ) -> Result<(), End> {
        let Response::Resync {
            session,
            generation,
            rev,
            view,
        } = response
        else {
            self.repairs.remove(sync);
            return self.finish(&id, response_value(response));
        };
        let deadline = Instant::now() + self.repair_limit();
        if let Some(r) = self.repairs.get_mut(sync) {
            r.rev = Some(rev);
            r.deadline = deadline;
        }
        let snapshot = self.out.snapshot(&session, generation, sync, rev, &view);
        self.send_for(&id, snapshot)?;
        self.finish(&id, Ok(json!({"rev": rev.to_string()})))
    }

    /// `installed` for a repair snapshot: once the executor has made the
    /// view ready again, answer `{}`.
    pub(super) fn repair_installed(
        &mut self,
        req: &Req,
        size: usize,
        session: SessionId,
        generation: Generation,
        sync: &str,
        rev: u64,
    ) -> Result<(), End> {
        let at = match self.repairs.get(sync) {
            Some(r)
                if r.at.session == session
                    && r.at.generation == generation
                    && r.rev == Some(rev) =>
            {
                r.at.clone()
            }
            _ => {
                return self.reply_now(
                    req,
                    Err(Refusal::new(
                        ErrorCode::StaleSession,
                        "no matching repair snapshot",
                    )),
                );
            }
        };
        let charge = match self.budget.admit_control(size, SMALL_FRAME, self.queued()) {
            Ok(c) => c,
            Err(r) => return self.reject(req, r, None),
        };
        self.repairs.remove(sync);
        let flight = Flight {
            resource: None,
            nonce: None,
            charge,
        };
        self.submit(
            req,
            Command::Resume { at },
            Lane::Control,
            super::frames::fresh(),
            flight,
        )
    }

    /// Close the sessions of repair snapshots the adapter never
    /// acknowledged, on the never-refused fence lane.
    pub(super) fn expire_repairs(&mut self, now: Instant) {
        let expired: Vec<String> = self
            .repairs
            .iter()
            .filter(|(_, r)| r.rev.is_some() && now > r.deadline)
            .map(|(sync, _)| sync.clone())
            .collect();
        for sync in expired {
            if let Some(r) = self.repairs.remove(&sync) {
                let fenced = self.ctx.exec.close_session(r.at).is_ok();
                log::limited("view.repair_timeout", json!({"fenced": fenced}));
            }
        }
    }
}

fn invalid_sync() -> Refusal {
    Refusal::new(
        ErrorCode::InvalidArgument,
        "a repair syncId is r followed by a decimal",
    )
}
