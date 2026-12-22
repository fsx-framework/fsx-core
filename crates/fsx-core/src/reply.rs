// SPDX-License-Identifier: GPL-3.0-only
//! A job's reply: called exactly once, and on an ordered path also the
//! carrier of the job's view changes, which reach that path before the
//! result.

use crate::admin::IdentityEvent;
use crate::containers::ContainerEvent;
use crate::executor::Response;
use crate::identity::DataEvent;
use crate::money::MoneyEvent;
use crate::outcome::Refusal;
use crate::projection::{Batch, Requires};
use crate::vehicles::VehicleEvent;
use fsx_types::ErrorCode;

type Done = Box<dyn FnOnce(Response, Option<Requires>) + Send>;

/// Takes a job's change batches ahead of its result, on the same ordered
/// path. Returns false once that path is gone: its link has ended and its
/// bindings are being closed.
pub type Sink = Box<dyn FnMut(Batch) -> bool + Send>;

/// Takes a job's changed stashes and drops (`inventory.container`) ahead of
/// its result, on the same ordered path as its view changes.
pub type ContainerSink = Box<dyn FnMut(Vec<ContainerEvent>) -> bool + Send>;

/// Takes a job's changed data store keys (`character.data`) ahead of its
/// result, on the same ordered path as its view changes.
pub type DataSink = Box<dyn FnMut(Vec<DataEvent>) -> bool + Send>;

/// Takes a job's changed vehicles (`vehicle.changed`) ahead of its result,
/// on the same ordered path.
pub type VehicleSink = Box<dyn FnMut(Vec<VehicleEvent>) -> bool + Send>;

/// Takes a job's `money` events (`money.payroll`, `invoice.changed`) ahead of
/// its result, on the same ordered path.
pub type MoneySink = Box<dyn FnMut(Vec<MoneyEvent>) -> bool + Send>;

/// Takes a job's `identity` events (`license.changed`, `character.created`,
/// `character.deleted`) ahead of its result, on the same ordered path.
pub type IdentitySink = Box<dyn FnMut(Vec<IdentityEvent>) -> bool + Send>;

/// A job's reply, called exactly once. Dropping it uncalled answers
/// `UNAVAILABLE`, or `OUTCOME_UNKNOWN` once a write may have started, so no
/// caller waits forever and none is told a write did not happen when it may
/// have.
pub struct Reply {
    done: Option<Done>,
    pub(crate) sink: Option<Sink>,
    /// The job's other event paths, boxed so a queued job stays small.
    pub(crate) events: Option<Box<Events>>,
    uncertain: bool,
}

/// A job's event paths beside its view changes, each on the same ordered
/// path ahead of its result.
#[derive(Default)]
pub(crate) struct Events {
    pub(crate) containers: Option<ContainerSink>,
    pub(crate) data: Option<DataSink>,
    pub(crate) vehicles: Option<VehicleSink>,
    pub(crate) money: Option<MoneySink>,
    pub(crate) identity: Option<IdentitySink>,
}

impl Reply {
    /// A reply that discards view changes. For callers without views.
    pub fn new(f: impl FnOnce(Response) + Send + 'static) -> Reply {
        Reply {
            done: Some(Box::new(move |r, _| f(r))),
            sink: None,
            events: None,
            uncertain: false,
        }
    }

    /// A reply on one ordered path: each change batch the job publishes
    /// goes to `sink` first, then the result and the revision its caller
    /// must see installed, if any, go to `done`.
    pub fn ordered(
        sink: impl FnMut(Batch) -> bool + Send + 'static,
        done: impl FnOnce(Response, Option<Requires>) + Send + 'static,
    ) -> Reply {
        Reply {
            done: Some(Box::new(done)),
            sink: Some(Box::new(sink)),
            events: None,
            uncertain: false,
        }
    }

    /// Also take the job's changed stashes and drops, on the same ordered
    /// path, ahead of its result.
    pub fn with_containers(
        mut self,
        sink: impl FnMut(Vec<ContainerEvent>) -> bool + Send + 'static,
    ) -> Reply {
        self.events.get_or_insert_default().containers = Some(Box::new(sink));
        self
    }

    /// Also take the job's changed data store keys, on the same ordered
    /// path, ahead of its result.
    pub fn with_data(mut self, sink: impl FnMut(Vec<DataEvent>) -> bool + Send + 'static) -> Reply {
        self.events.get_or_insert_default().data = Some(Box::new(sink));
        self
    }

    /// Also take the job's changed vehicles, on the same ordered path,
    /// ahead of its result.
    pub fn with_vehicles(
        mut self,
        sink: impl FnMut(Vec<VehicleEvent>) -> bool + Send + 'static,
    ) -> Reply {
        self.events.get_or_insert_default().vehicles = Some(Box::new(sink));
        self
    }

    /// Also take the job's `money` events, on the same ordered path, ahead
    /// of its result.
    pub fn with_money(
        mut self,
        sink: impl FnMut(Vec<MoneyEvent>) -> bool + Send + 'static,
    ) -> Reply {
        self.events.get_or_insert_default().money = Some(Box::new(sink));
        self
    }

    /// Also take the job's `identity` events, on the same ordered path,
    /// ahead of its result.
    pub fn with_identity(
        mut self,
        sink: impl FnMut(Vec<IdentityEvent>) -> bool + Send + 'static,
    ) -> Reply {
        self.events.get_or_insert_default().identity = Some(Box::new(sink));
        self
    }

    /// Mark that the job's write is about to start: if the reply is now
    /// dropped uncalled, the outcome is unknown.
    pub(crate) fn set_uncertain(&mut self, uncertain: bool) {
        self.uncertain = uncertain;
    }

    pub fn send(self, response: Response) {
        self.finish(response, None);
    }

    pub(crate) fn finish(mut self, response: Response, requires: Option<Requires>) {
        if let Some(f) = self.done.take() {
            f(response, requires);
        }
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        if let Some(f) = self.done.take() {
            let refusal = if self.uncertain {
                Refusal::new(
                    ErrorCode::OutcomeUnknown,
                    "executor stopped during the write",
                )
            } else {
                Refusal::new(ErrorCode::Unavailable, "executor is stopped")
            };
            f(Response::Refused(refusal), None);
        }
    }
}

impl std::fmt::Debug for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.done.is_some() {
            "Reply(pending)"
        } else {
            "Reply(sent)"
        })
    }
}
