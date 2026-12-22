// SPDX-License-Identifier: GPL-3.0-only
//! The FSX core: the live session registry, the storage interface and the
//! single ordered executor that owns both. Handlers receive a verified
//! context; no script callback, socket or file I/O runs inside a storage
//! transaction.

pub mod admin;
pub mod containers;
pub mod executor;
mod hold;
pub mod identity;
pub mod inventory;
pub mod money;
pub mod outcome;
pub mod projection;
pub mod queue;
pub mod recent;
pub mod registry;
pub mod reply;
pub mod roster;
pub mod storage;
pub mod timing;
pub mod vehicles;

pub use executor::{At, Clock, Command, Executor, Handle, Ids, Job, Reply, Response};
pub use outcome::{Answer, Fault, Receipt, Refusal, Status};
pub use projection::{Batch, Requires, Update};
pub use storage::{
    Actor, BagPage, BagSummary, CharacterSummary, GroupState, Membership, Scope, StackView,
    StatusValue, Storage,
};
