// SPDX-License-Identifier: GPL-3.0-only
//! The replies and events of a group of commits, held until the group is
//! durable.
//!
//! Jobs of a group run and commit one after another, but what they answer
//! and publish waits here in executor order. [`Hold::release`] sends it all
//! once the storage flushed; [`Hold::fail`] drops the events and answers
//! every job as unknown instead. Dropping a hold drops its replies, which
//! then answer for themselves (`crate::reply`).

use crate::executor::Response;
use crate::outcome::{Fault, Refusal};
use crate::projection::Requires;
use crate::reply::{Events, Reply, Sink};
use fsx_types::ErrorCode;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// A group ends at this many jobs or this long after its first one, so no
/// answer waits long for the jobs behind it.
const MAX_JOBS: usize = 64;
const MAX_TIME: Duration = Duration::from_millis(8);

enum Held {
    Event(Box<dyn FnOnce() + Send>),
    Answer {
        reply: Reply,
        response: Box<Response>,
        requires: Option<Requires>,
        mutates: bool,
    },
}

type Queue = Arc<Mutex<Vec<Held>>>;

fn push(queue: &Queue, held: Held) {
    queue
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(held);
}

pub(crate) struct Hold {
    queue: Queue,
    began: Instant,
    jobs: usize,
}

impl Hold {
    pub(crate) fn new() -> Hold {
        Hold {
            queue: Queue::default(),
            began: Instant::now(),
            jobs: 0,
        }
    }

    pub(crate) fn is_full(&self) -> bool {
        self.jobs >= MAX_JOBS || self.began.elapsed() >= MAX_TIME
    }

    /// `sink` with what it is given held instead of sent.
    fn sink<T: Send + 'static>(
        &self,
        sink: Box<dyn FnMut(T) -> bool + Send>,
    ) -> Box<dyn FnMut(T) -> bool + Send> {
        let (queue, sink) = (self.queue.clone(), Arc::new(Mutex::new(sink)));
        Box::new(move |value| {
            let sink = sink.clone();
            push(
                &queue,
                Held::Event(Box::new(move || {
                    // A path that is gone closes its own bindings.
                    let _ = (sink.lock().unwrap_or_else(PoisonError::into_inner))(value);
                })),
            );
            true
        })
    }

    pub(crate) fn changes(&self, sink: Sink) -> Sink {
        self.sink(sink)
    }

    pub(crate) fn events(&self, events: Events) -> Events {
        Events {
            containers: events.containers.map(|s| self.sink(s)),
            data: events.data.map(|s| self.sink(s)),
            vehicles: events.vehicles.map(|s| self.sink(s)),
            money: events.money.map(|s| self.sink(s)),
            identity: events.identity.map(|s| self.sink(s)),
        }
    }

    pub(crate) fn answer(
        &mut self,
        reply: Reply,
        response: Response,
        requires: Option<Requires>,
        mutates: bool,
    ) {
        self.jobs += 1;
        push(
            &self.queue,
            Held::Answer {
                reply,
                response: Box::new(response),
                requires,
                mutates,
            },
        );
    }

    fn take(self) -> Vec<Held> {
        std::mem::take(&mut *self.queue.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// The group is durable: send everything, in order.
    pub(crate) fn release(self) {
        for held in self.take() {
            match held {
                Held::Event(send) => send(),
                Held::Answer {
                    reply,
                    response,
                    requires,
                    ..
                } => reply.finish(*response, requires),
            }
        }
    }

    /// The group may not be durable: publish nothing. A write's outcome is
    /// unknown, unless it was refused, which wrote nothing; a read may have
    /// seen what is now lost.
    pub(crate) fn fail(self, fault: &Fault) {
        for held in self.take() {
            if let Held::Answer {
                reply,
                response,
                mutates,
                ..
            } = held
            {
                let response = match *response {
                    r @ Response::Refused(_) => r,
                    _ => {
                        let code = if mutates {
                            fault.code()
                        } else {
                            ErrorCode::Unavailable
                        };
                        Response::Refused(Refusal::new(code, "storage fault; the core is stopping"))
                    }
                };
                reply.finish(response, None);
            }
        }
    }
}
