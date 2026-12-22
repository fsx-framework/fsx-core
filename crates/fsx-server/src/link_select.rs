// SPDX-License-Identifier: GPL-3.0-only
//! Character selection on the link: a select's revision 1 snapshot goes out
//! first, the adapter acknowledges it with `installed`, and only that
//! activation answers the select. Loads that are never acknowledged expire
//! after the hydration limit; logout, drain or retiring the owner answer them
//! at once.

use super::admit::SMALL_FRAME;
use super::{End, Flight, Link, Pending};
use crate::calls::response_value;
use crate::log;
use crate::wire::Req;
use fsx_core::executor::{At, Command, Job, Lane, Reply, Response};
use fsx_core::outcome::Refusal;
use fsx_types::{ErrorCode, Generation, RequestId, SessionId};
use serde_json::json;
use std::time::{Duration, Instant};

impl Link {
    /// A select's snapshot: send it and hold the select until `installed`.
    pub(super) fn select_snapshot(
        &mut self,
        id: RequestId,
        session: SessionId,
        generation: Generation,
        view: serde_json::Value,
        is_new: bool,
    ) -> Result<(), End> {
        let at = At {
            session: session.clone(),
            generation,
        };
        if self.draining {
            // No new view while stopping: return the session to selection.
            self.deselect(at);
            let refusal = Refusal::new(ErrorCode::Unavailable, "core is draining");
            return self.finish(&id, Err(refusal));
        }
        let sync = id.to_string();
        let mut frame = self.out.snapshot(&session, generation, &sync, 1, &view);
        // The character's first selection ever.
        if is_new {
            frame["isNew"] = true.into();
        }
        let hydration = Duration::from_millis(self.ctx.cfg.limits.hydration_ms);
        let owner = self.flights.get(&id.get()).and_then(|f| f.resource.clone());
        self.selects.insert(
            sync,
            Pending {
                request: id,
                at,
                deadline: Instant::now() + hydration,
                owner,
            },
        );
        self.send_for(&id, frame)
    }

    /// An activation answers both the installed request and its select.
    pub(super) fn activated(&mut self, id: RequestId, response: Response) -> Result<(), End> {
        let pending = self
            .activations
            .remove(&id.get())
            .and_then(|sync| self.selects.remove(&sync));
        let Some(pending) = pending else {
            return self.finish(&id, response_value(response));
        };
        let ok = matches!(response, Response::Activated { .. });
        let select_reply = response_value(response.clone());
        let installed_reply = if ok {
            Ok(json!({}))
        } else {
            select_reply.clone()
        };
        self.finish(&id, installed_reply)?;
        // A refusal other than staleness leaves the session loading:
        // return it to selection so the player can choose again.
        if !ok && !matches!(&response, Response::Refused(r) if r.code == ErrorCode::StaleSession) {
            self.deselect(pending.at.clone());
        }
        self.finish(&pending.request, select_reply)
    }

    /// The adapter installed a snapshot: activate that exact generation.
    pub(super) fn installed(
        &mut self,
        req: &Req,
        size: usize,
        session: SessionId,
        generation: Generation,
        sync: String,
        rev: u64,
    ) -> Result<(), End> {
        let matches = self
            .selects
            .get(&sync)
            .is_some_and(|p| p.at.session == session && p.at.generation == generation && rev == 1);
        if !matches || self.activations.values().any(|s| *s == sync) {
            return self.reply_now(
                req,
                Err(Refusal::new(
                    ErrorCode::StaleSession,
                    "no matching loading selection",
                )),
            );
        }
        // Its result and the batch activation may publish; the select's
        // own result was reserved by the select.
        let charge = match self
            .budget
            .admit_control(size, 2 * SMALL_FRAME, self.queued())
        {
            Ok(c) => c,
            Err(r) => return self.reject(req, r, None),
        };
        self.activations.insert(req.id.get(), sync);
        let command = Command::Activate {
            at: At {
                session,
                generation,
            },
        };
        let flight = Flight {
            resource: None,
            nonce: None,
            charge,
        };
        self.submit(req, command, Lane::Control, super::frames::fresh(), flight)
    }

    /// Return a loading session to selection. Fire and forget: a failure is
    /// logged, and a later select from the loading state replaces the load.
    pub(super) fn deselect(&self, at: At) {
        let job = Job {
            command: Command::Deselect { at },
            deadline: Instant::now() + Duration::from_millis(self.ctx.cfg.limits.call_ms),
            cancelled: super::frames::fresh(),
            reply: Reply::new(|r| {
                if let Response::Refused(r) = r
                    && r.code != ErrorCode::StaleSession
                {
                    log::limited("load.abandon_failed", json!({"code": r.code.as_str()}));
                }
            }),
        };
        let _ = self.ctx.exec.submit(job);
    }

    /// Answer a pending select with `refusal`, optionally returning its
    /// session to selection.
    pub(super) fn abandon(&mut self, sync: &str, refusal: Refusal, deselect: bool) {
        let Some(p) = self.selects.remove(sync) else {
            return;
        };
        if deselect {
            self.deselect(p.at);
        }
        // A frame that no longer fits ends the link at its next send.
        let _ = self.finish(&p.request, Err(refusal));
    }

    /// Pending loads matching `pick`, except those already activating.
    pub(super) fn pending_where(&self, pick: impl Fn(&Pending) -> bool) -> Vec<String> {
        self.selects
            .iter()
            .filter(|(sync, p)| pick(p) && !self.activations.values().any(|s| s == *sync))
            .map(|(sync, _)| sync.clone())
            .collect()
    }

    /// Abandon loads the adapter never acknowledged: back to selection under
    /// a new generation.
    pub(super) fn expire_loads(&mut self, now: Instant) {
        for sync in self.pending_where(|p| now > p.deadline) {
            let refusal = Refusal::new(
                ErrorCode::DeadlineExceeded,
                "the snapshot was not installed in time",
            );
            self.abandon(&sync, refusal, true);
        }
    }

    /// Drain starts: no load will complete, so answer them all now.
    pub(super) fn abandon_all(&mut self) {
        for sync in self.pending_where(|_| true) {
            self.abandon(
                &sync,
                Refusal::new(ErrorCode::Unavailable, "core is draining"),
                true,
            );
        }
    }
}
