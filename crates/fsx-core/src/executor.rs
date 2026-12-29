// SPDX-License-Identifier: GPL-3.0-only
//! The ordered executor.
//!
//! A dedicated OS thread owns the storage and the session registry and runs
//! one job at a time. Jobs wait in bounded lanes (`crate::queue`): control
//! work first, then gameplay round-robin across resources and then across
//! actors, FIFO within one resource and actor. Work cancelled or past its
//! deadline before it starts never executes. Any storage fault ends normal
//! processing: the job that hit it gets `OUTCOME_UNKNOWN` or
//! `INTEGRITY_FAILURE` (a read gets `UNAVAILABLE`), later jobs get
//! `UNAVAILABLE`, and the process is expected to stop and rehydrate under a
//! new epoch. The faulted connection is never used again.
//!
//! Connection and session closes take a separate fence lane that is never
//! refused by load: the executor applies every pending fence before it
//! selects the next job, so a full queue or an expired deadline cannot leave
//! a dead binding holding its account.
//!
//! Every job's reply is called exactly once. A [`Reply`] that is dropped
//! without being called answers itself: `OUTCOME_UNKNOWN` if its write may
//! have started, otherwise `UNAVAILABLE`.
//!
//! The executor is runtime-agnostic: replies go through a callback, so the
//! server can bridge them into its async transport. A reply made with
//! [`Reply::ordered`] also carries the job's projected view changes: every batch the job publishes reaches the same ordered path
//! before its result, and a result whose own view changed carries the
//! revision the caller must see installed.

use crate::outcome::{Fault, Receipt, Refusal};
use crate::projection::{Fields, Requires};
use crate::registry::{Registry, SessionState};
pub use crate::reply::{Reply, Sink};
use crate::roster::GroupView;
use crate::storage::{Actor, CharacterSummary, Scope, StackView, Storage};
use fsx_domain::economy::{Transfer, WalletState};
use fsx_domain::groups::{self, GroupId};
use fsx_domain::identity::{CreateCharacter, Identifier};
use fsx_domain::inventory::{ContainerVersion, MoveStack};
use fsx_types::{
    AccountId, CharacterId, ConnectionNonce, EraId, ErrorCode, FinalSource, Generation,
    OperationId, ResourceName, SessionId,
};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

/// Fresh identifiers. The server supplies secure randomness (at least 128
/// bits); tests supply a deterministic sequence.
pub trait Ids: Send {
    fn account(&mut self) -> AccountId;
    fn character(&mut self) -> CharacterId;
    fn session(&mut self) -> SessionId;
    /// 64 bits for a new drop ID (`drop_` and 16 hex digits). The server
    /// draws them from secure randomness; by default they are a digest of a
    /// fresh session ID, which is enough for deterministic tests.
    fn drop_bits(&mut self) -> u64 {
        let session = self.session();
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for b in session.as_str().bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h
    }

    /// 64 bits for a new ban ID (`ban_` and 16 hex digits). The server draws
    /// them from secure randomness; by default, like
    /// [`Ids::drop_bits`], a digest of a fresh session ID.
    fn ban_bits(&mut self) -> u64 {
        self.drop_bits()
    }
}

/// Wall-clock seconds for stored timestamps. Never used for ordering.
pub trait Clock: Send {
    fn now(&self) -> i64;

    /// Wall-clock milliseconds: status values and their decay. Whole seconds
    /// unless the clock knows better.
    fn now_ms(&self) -> i64 {
        self.now().saturating_mul(1000)
    }
}

/// A session-scoped request names its exact session and generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct At {
    pub session: SessionId,
    pub generation: Generation,
}

/// Ordered work. The resource on scoped commands is the runtime-verified
/// caller; the server checks its grants before submitting.
#[derive(Clone, Debug)]
pub enum Command {
    /// Final-source binding: find or create the account, open a session.
    /// A storage fault here reports `OUTCOME_UNKNOWN`: the account may or
    /// may not exist, and a later bind of the same identifier finds it.
    Bind {
        nonce: ConnectionNonce,
        source: FinalSource,
        identifier: Identifier,
        /// The connection's hardware token digests, at most 16, recorded with
        /// the account after the bind.
        tokens: Vec<fsx_domain::admin::TokenHash>,
    },
    ListCharacters {
        at: At,
    },
    /// Choose a character: advance the generation, start loading, and return
    /// the snapshot the adapter must install and acknowledge.
    SelectCharacter {
        at: At,
        character: CharacterId,
    },
    /// The adapter installed the snapshot for this generation: activate it.
    Activate {
        at: At,
    },
    /// Logout, or an abandoned load: back to selection under a new
    /// generation, releasing the character.
    Deselect {
        at: At,
    },
    CreateCharacter {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: CreateCharacter,
    },
    /// A receipt of the session's actor, or without a session the
    /// resource's own (a resource-level write's).
    GetOperation {
        at: Option<At>,
        resource: ResourceName,
        operation: OperationId,
    },
    ResolveOperation {
        at: Option<At>,
        resource: ResourceName,
        operation: OperationId,
    },
    /// Page this actor's receipts for the resource, newest first.
    RecentOperations {
        at: At,
        resource: ResourceName,
        cursor: Option<String>,
    },
    /// `money.transfer` from the session's ready character.
    Transfer {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: Transfer,
    },
    /// The session's ready character's balance.
    Balance {
        at: At,
    },
    /// `groups.assign` by the ready character. A committed change to an
    /// online target's primary grade resets its duty after commit.
    AssignGroup {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: groups::AssignGroup,
    },
    /// `groups.remove` by the ready character.
    RemoveGroup {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: groups::RemoveGroup,
    },
    /// `groups.setPrimary` for the ready character itself.
    SetPrimaryGroup {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: groups::SetPrimary,
    },
    /// Session-only duty for the current primary group, guarded by the
    /// current view revision.
    SetDuty {
        at: At,
        enabled: bool,
        expected_rev: u64,
    },
    /// The ready character's memberships, job, duty and view revision.
    ListGroups {
        at: At,
    },
    /// A page of a group's members, offline ones included:
    /// for a ready actor who manages the group, or without a session for
    /// a resource with `groups.read_any`.
    GroupMembers {
        at: Option<At>,
        group: GroupId,
        /// Lowercase text the display name must contain.
        name: Option<String>,
        cursor: Option<String>,
    },
    /// A staff change on any character: resource-level.
    ManageGroupAny {
        resource: ResourceName,
        operation: OperationId,
        input: groups::ManageAny,
    },
    /// Ready members of a group, or those on duty with it as primary.
    /// Advisory: a count never authorizes a mutation.
    CountGroup {
        group: GroupId,
        duty_only: bool,
    },
    /// Page the ready character's bag in slot order.
    ListInventory {
        at: At,
        cursor: Option<String>,
    },
    /// Move a stack inside the ready character's bag.
    MoveInventory {
        at: At,
        resource: ResourceName,
        operation: OperationId,
        input: MoveStack,
    },
    /// The adapter lost the view's stream order: mark the ready view
    /// repairing and return its full snapshot at its current revision. A
    /// repairing view leaves the ready indexes and refuses gameplay with
    /// `NOT_READY` until [`Command::Resume`].
    Repair {
        at: At,
    },
    /// The adapter installed a repair snapshot: the view is ready again,
    /// with its session duty and indexes restored. No load event.
    Resume {
        at: At,
    },
    /// An ordered read of one projected field and the view revision.
    ReadFresh {
        at: At,
        field: String,
    },
    /// `shop.offer` and `shop.purchase`, in `executor_shop.rs`.
    Shop(ShopCommand),
    /// Stashes, drops and giving, in `executor_containers.rs`. Boxed: its
    /// inputs are the largest of any command.
    Containers(Box<ContainerCommand>),
    /// `inventory.use` and `status.adjust`, in `executor_status.rs`.
    Status(StatusCommand),
    /// Profiles, deletion, lookup, the data store, session state and
    /// moderation, in `executor_identity.rs`. Boxed: its profile inputs are
    /// large.
    Identity(Box<IdentityCommand>),
    /// `inventory.grant`, `inventory.take` and `inventory.setMetadata`, in
    /// `executor_items.rs`. Boxed: its inputs carry metadata.
    Items(Box<ItemCommand>),
    /// Vehicles, in `executor_vehicles.rs`. Boxed: its inputs carry props.
    Vehicles(Box<VehicleCommand>),
    /// Account kinds, pay and charges, group accounts, invoices and payroll,
    /// in `executor_money.rs`.
    Money(Box<MoneyCommand>),
    /// Licences, anti-cheat bans, character admin and account data, in
    /// `executor_admin.rs`.
    Admin(Box<AdminCommand>),
    /// A change the adapter already answered: `command` acts for
    /// `character`, whatever session it names.
    Decided {
        character: Option<CharacterId>,
        command: Box<Command>,
    },
}

impl Command {
    /// Whether the command may write. A fault on a write is uncertain.
    pub fn mutates(&self) -> bool {
        matches!(
            self,
            Command::Bind { .. }
                | Command::CreateCharacter { .. }
                | Command::ResolveOperation { .. }
                | Command::Transfer { .. }
                | Command::AssignGroup { .. }
                | Command::RemoveGroup { .. }
                | Command::SetPrimaryGroup { .. }
                | Command::ManageGroupAny { .. }
                | Command::MoveInventory { .. }
        ) || matches!(self, Command::Shop(c) if c.mutates())
            || matches!(self, Command::Containers(c) if c.mutates())
            || matches!(self, Command::Status(c) if c.mutates())
            || matches!(self, Command::Identity(c) if c.mutates())
            || matches!(self, Command::Items(c) if c.mutates())
            || matches!(self, Command::Vehicles(c) if c.mutates())
            || matches!(self, Command::Money(c) if c.mutates())
            || matches!(self, Command::Admin(c) if c.mutates())
            || matches!(self, Command::Decided { command, .. } if command.mutates())
    }

    /// Whether the command only asks, so it may go ahead of other lanes'
    /// writes (`crate::queue`). Stricter than not [`Command::mutates`]: a
    /// logout or a duty change records no receipt, but overtaking the
    /// writes queued for its player would make them fail.
    pub fn only_reads(&self) -> bool {
        !self.mutates()
            && !matches!(
                self,
                Command::SelectCharacter { .. }
                    | Command::Activate { .. }
                    | Command::Deselect { .. }
                    | Command::SetDuty { .. }
                    | Command::Repair { .. }
                    | Command::Resume { .. }
            )
    }

    /// Whether somebody was already told that the command is done, so it is
    /// never turned away: no deadline, and a place in the queue whatever
    /// its length. The adapter bounds how many there are.
    pub fn is_settled(&self) -> bool {
        matches!(self, Command::Decided { command, .. } if command.mutates())
    }

    /// Whether the command may post a ledger transaction, so its job
    /// publishes `money.changed`.
    pub fn moves_money(&self) -> bool {
        matches!(
            self,
            Command::CreateCharacter { .. } | Command::Transfer { .. }
        ) || matches!(self, Command::Shop(c) if c.mutates())
            || matches!(
                self,
                Command::Money(c) if matches!(**c, MoneyCommand::Call { .. } | MoneyCommand::ResourceCall { .. } | MoneyCommand::Payroll)
            )
            || matches!(self, Command::Decided { command, .. } if command.moves_money())
    }

    /// A static name for the command's kind, for bounded diagnostics
    /// (`crate::timing`). Carries no identifier.
    pub fn label(&self) -> &'static str {
        match self {
            Command::Bind { .. } => "bind",
            Command::ListCharacters { .. } => "character.list",
            Command::SelectCharacter { .. } => "character.select",
            Command::Activate { .. } => "activate",
            Command::Deselect { .. } => "character.logout",
            Command::CreateCharacter { .. } => "character.create",
            Command::GetOperation { .. } => "operation.get",
            Command::ResolveOperation { .. } => "operation.resolve",
            Command::RecentOperations { .. } => "operation.recent",
            Command::Transfer { .. } => "money.transfer",
            Command::Balance { .. } => "money.balance",
            Command::AssignGroup { .. } => "groups.assign",
            Command::RemoveGroup { .. } => "groups.remove",
            Command::SetPrimaryGroup { .. } => "groups.setPrimary",
            Command::SetDuty { .. } => "groups.setDuty",
            Command::ListGroups { .. } => "groups.list",
            Command::CountGroup { .. } => "groups.count",
            Command::GroupMembers { .. } => "groups.members",
            Command::ManageGroupAny { .. } => "groups.manageAny",
            Command::ListInventory { .. } => "inventory.list",
            Command::MoveInventory { .. } => "inventory.move",
            Command::Repair { .. } => "repair",
            Command::Resume { .. } => "installed",
            Command::ReadFresh { .. } => "readFresh",
            Command::Shop(c) => c.label(),
            Command::Containers(c) => c.label(),
            Command::Status(c) => c.label(),
            Command::Identity(c) => c.label(),
            Command::Items(c) => c.label(),
            Command::Vehicles(c) => c.label(),
            Command::Money(c) => c.label(),
            Command::Admin(c) => c.label(),
            Command::Decided { command, .. } => command.label(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Response {
    Bound {
        session: SessionId,
        generation: Generation,
        /// The account's redacted reference, if the storage makes one.
        account_ref: Option<String>,
        /// The account's character slots.
        slots: crate::admin::AccountSlots,
    },
    Characters(Vec<CharacterSummary>),
    /// A loading generation's full snapshot at revision 1.
    Snapshot {
        session: SessionId,
        generation: Generation,
        view: serde_json::Value,
        /// The character's first selection ever (`isNew`).
        is_new: bool,
    },
    /// The generation is ready.
    Activated {
        generation: Generation,
    },
    /// Back to selection under this generation.
    Selecting {
        generation: Generation,
    },
    Receipt(Receipt),
    /// One page of receipts and the cursor for the next, if any.
    Page {
        items: Vec<Receipt>,
        next: Option<String>,
    },
    /// A ready character's balance and currency.
    Balance(WalletState),
    /// Duty and view revision after `SetDuty`.
    Duty {
        duty: bool,
        rev: u64,
    },
    /// A ready character's group state and view revision.
    Groups {
        view: GroupView,
        rev: u64,
    },
    /// A repaired view is ready again.
    Resumed {
        generation: Generation,
    },
    /// A repaired view's full snapshot at its current revision.
    Resync {
        session: SessionId,
        generation: Generation,
        rev: u64,
        view: serde_json::Value,
    },
    /// One projected field (`null` when absent) and the view revision.
    Fresh {
        value: serde_json::Value,
        rev: u64,
    },
    /// A ready count.
    Count(usize),
    /// One page of a bag, its version and the cursor for the next, if any.
    Inventory {
        version: ContainerVersion,
        items: Vec<StackView>,
        next: Option<String>,
    },
    /// The active terms of an offer.
    Offer(fsx_domain::shop::Terms),
    /// One page of any container and the cursor for the next, if any.
    Container {
        page: crate::containers::ContainerPage,
        next: Option<String>,
    },
    /// One page of open drops and the cursor for the next, if any.
    Drops {
        items: Vec<crate::containers::DropView>,
        next: Option<String>,
    },
    /// Drops the timer closed.
    Expired(usize),
    /// A read's wire value, built on the executor.
    Value(serde_json::Value),
    /// One page of vehicles and the cursor for the next, if any.
    Vehicles {
        items: Vec<fsx_domain::vehicles::Vehicle>,
        next: Option<String>,
    },
    /// One vehicle.
    Vehicle(Box<fsx_domain::vehicles::Vehicle>),
    /// One page of the actor's ledger entries and the next cursor, if any.
    History {
        items: Vec<crate::money::HistoryEntry>,
        next: Option<String>,
    },
    /// A group account's balance and currency.
    GroupBalance {
        group: GroupId,
        balance: i64,
        currency: fsx_domain::economy::Currency,
    },
    /// One page of invoices and the next cursor, if any.
    Invoices {
        items: Vec<crate::money::InvoiceView>,
        next: Option<String>,
    },
    /// Characters a payroll run paid.
    Payroll(usize),
    Refused(Refusal),
}

#[derive(Debug)]
pub struct Job {
    pub command: Command,
    /// Latest start time. Work not started by then is refused unexecuted.
    pub deadline: Instant,
    /// Set when the caller, such as a retired resource instance, no longer
    /// wants the result.
    pub cancelled: Arc<AtomicBool>,
    pub reply: Reply,
}

pub use crate::queue::{Lane, Stats};
pub use run::{Executor, Handle, MAX_PENDING_CLOSES};

struct Worker<S> {
    storage: S,
    era: EraId,
    ids: Box<dyn Ids>,
    clock: Box<dyn Clock>,
    registry: Registry,
    shared: Arc<run::Shared>,
    /// The running job's change path, if it has one.
    sink: Option<Sink>,
    /// The running job's path for changed stashes and drops.
    containers: Option<crate::reply::ContainerSink>,
    /// The running job's path for changed data store keys.
    data: Option<crate::reply::DataSink>,
    /// The running job's path for changed vehicles.
    vehicles: Option<crate::reply::VehicleSink>,
    /// The running job's path for `money` events.
    money: Option<crate::reply::MoneySink>,
    /// The running job's path for `identity` events.
    identity: Option<crate::reply::IdentitySink>,
    /// The revision the running job's caller must see installed.
    requires: Option<Requires>,
    /// The newest ledger sequence whose `money.changed` events were
    /// published; read at the first job that may post money.
    ledger_seen: Option<u64>,
    /// Whom the running command acts for when the adapter decided it.
    decided: Option<CharacterId>,
    /// Replies and events of the open group of commits, if one is open.
    hold: Option<crate::hold::Hold>,
}

impl<S: Storage> Worker<S> {
    fn execute(&mut self, command: Command) -> Result<Response, Fault> {
        let now = self.clock.now();
        Ok(match command {
            Command::Bind {
                nonce,
                source,
                identifier,
                tokens,
            } => {
                if let Err(r) = self.registry.admit(&nonce, source) {
                    return Ok(Response::Refused(r));
                }
                let fresh = self.ids.account();
                let account = match self.storage.bind_account(&identifier, &fresh, now)? {
                    Ok((account, _created)) => account,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                let id = self.ids.session();
                let (session, generation) =
                    match self.registry.bind(id, account.clone(), nonce, source) {
                        Ok(s) => (s.id.clone(), s.generation),
                        Err(r) => return Ok(Response::Refused(r)),
                    };
                if !tokens.is_empty() {
                    self.storage
                        .bind_tokens(&account, &tokens, self.clock.now_ms())?;
                }
                Response::Bound {
                    session,
                    generation,
                    account_ref: self.storage.account_ref(&account)?,
                    slots: self.storage.account_slots(&account)?,
                }
            }
            Command::ListCharacters { at } => match self.selecting(&at) {
                Ok(account) => Response::Characters(self.storage.characters(&account)?),
                Err(r) => Response::Refused(r),
            },
            Command::SelectCharacter { at, character } => {
                // A select may replace a load that was never acknowledged.
                let account = match self.selectable(&at) {
                    Ok(a) => a,
                    Err(r) => return Ok(Response::Refused(r)),
                };
                let Some(summary) = self.storage.character(&account, &character)? else {
                    // The same answer for another account's character.
                    return Ok(refused(
                        ErrorCode::Forbidden,
                        "no such character for this account",
                    ));
                };
                self.open_view(&at, &summary)?
            }
            Command::Activate { at } => self.activate(&at)?,
            Command::Deselect { at } => {
                if let Ok(s) = self.registry.current(&at.session, at.generation)
                    && s.state == SessionState::Selecting
                {
                    // Already selecting: nothing to fence, no generation spent.
                    return Ok(Response::Selecting {
                        generation: s.generation,
                    });
                }
                match self
                    .registry
                    .advance(&at.session, at.generation, SessionState::Selecting)
                {
                    Ok(s) => Response::Selecting {
                        generation: s.generation,
                    },
                    Err(r) => Response::Refused(r),
                }
            }
            Command::CreateCharacter {
                at,
                resource,
                operation,
                input,
            } => match self
                .selecting(&at)
                .and_then(|_| self.scope(&at, resource, operation))
            {
                Ok(scope) => {
                    let id = self.ids.character();
                    let a = self
                        .storage
                        .create_character(&scope, &self.era, &input, &id, now)?;
                    self.created(&a, &id, input.slot.get());
                    answer(a)
                }
                Err(r) => Response::Refused(r),
            },
            Command::GetOperation {
                at,
                resource,
                operation,
            } => match self.scope_of(at.as_ref(), resource, operation) {
                Ok(scope) => answer(self.storage.get(&scope, &self.era)?),
                Err(r) => Response::Refused(r),
            },
            Command::ResolveOperation {
                at,
                resource,
                operation,
            } => match self.scope_of(at.as_ref(), resource, operation) {
                Ok(scope) => answer(self.storage.resolve(&scope, &self.era, now)?),
                Err(r) => Response::Refused(r),
            },
            Command::RecentOperations {
                at,
                resource,
                cursor,
            } => match self.actor(&at) {
                Ok(actor) => {
                    crate::recent::page(&mut self.storage, &actor, &resource, cursor.as_deref())?
                }
                Err(r) => Response::Refused(r),
            },
            Command::ListInventory { at, cursor } => match self.ready(&at) {
                Ok(character) => {
                    crate::inventory::list(&mut self.storage, &character, cursor.as_deref())?
                }
                Err(r) => Response::Refused(r),
            },
            Command::MoveInventory {
                at,
                resource,
                operation,
                input,
            } => match self.ready(&at) {
                Ok(character) => {
                    let scope = Scope {
                        actor: Actor::Character(character.clone()),
                        resource,
                        operation,
                    };
                    let a = self
                        .storage
                        .inventory_move(&scope, &self.era, &input, now)?;
                    if committed(&a) {
                        self.publish_after(&at, &[character], Fields::INVENTORY)?;
                    }
                    answer(a)
                }
                Err(r) => Response::Refused(r),
            },
            Command::Transfer {
                at,
                resource,
                operation,
                input,
            } => match self.ready(&at) {
                Ok(character) => {
                    let scope = Scope {
                        actor: Actor::Character(character.clone()),
                        resource,
                        operation,
                    };
                    let a = self.storage.transfer(&scope, &self.era, &input, now)?;
                    if committed(&a) {
                        // Payer, then recipient: the batch's executor order.
                        self.publish_after(&at, &[character, input.to.clone()], Fields::MONEY)?;
                    }
                    answer(a)
                }
                Err(r) => Response::Refused(r),
            },
            Command::Balance { at } => match self.ready(&at) {
                Ok(character) => match self.storage.balance(&character)? {
                    Ok(wallet) => Response::Balance(wallet),
                    Err(r) => Response::Refused(r),
                },
                Err(r) => Response::Refused(r),
            },
            other @ (Command::Repair { .. }
            | Command::Resume { .. }
            | Command::ReadFresh { .. }) => self.view_command(other)?,
            Command::Shop(c) => self.shop_command(c, now)?,
            Command::Containers(c) => self.container_command(*c, now)?,
            Command::Status(c) => self.status_command(c)?,
            Command::Identity(c) => self.identity_command(*c, now)?,
            Command::Items(c) => self.item_command(*c, now)?,
            Command::Vehicles(c) => self.vehicle_command(*c, now)?,
            Command::Money(c) => self.money_command(*c, now)?,
            Command::Admin(c) => self.admin_command(*c)?,
            Command::Decided { character, command } => self.execute_decided(character, *command)?,
            other => self.group_command(other, now)?,
        })
    }
}

pub use crate::recent::PAGE;

fn refused(code: ErrorCode, message: &'static str) -> Response {
    Response::Refused(Refusal::new(code, message))
}

#[path = "executor_groups.rs"]
mod group_commands;
#[path = "executor_shop.rs"]
mod shop_commands;
pub use shop_commands::ShopCommand;

#[path = "executor_containers.rs"]
mod container_commands;
pub use container_commands::{ContainerCommand, EXPIRE_BATCH};
#[path = "executor_status.rs"]
mod status_commands;
pub use status_commands::StatusCommand;
#[path = "executor_identity.rs"]
mod identity_commands;
pub use identity_commands::{IdentityCommand, ban_value};
#[path = "executor_items.rs"]
mod item_commands;
pub use item_commands::{Ask, ItemCommand};
#[path = "executor_vehicles.rs"]
mod vehicle_commands;
pub use vehicle_commands::VehicleCommand;

#[path = "executor_money.rs"]
mod money_commands;
pub use money_commands::{MONEY_EVENTS_PER_FRAME, MoneyCommand, PAYROLL_VIEWS_PER_BATCH};

#[path = "executor_admin.rs"]
mod admin_commands;
pub use admin_commands::AdminCommand;

#[path = "executor_views.rs"]
mod view_commands;

#[path = "executor_session.rs"]
mod session_checks;

#[path = "executor_run.rs"]
mod run;

/// Whether an answer is a committed receipt, new or stored.
fn committed(a: &Result<Receipt, Refusal>) -> bool {
    matches!(a, Ok(r) if r.status == crate::outcome::Status::Committed)
}

fn answer(a: Result<Receipt, Refusal>) -> Response {
    match a {
        Ok(r) => Response::Receipt(r),
        Err(r) => Response::Refused(r),
    }
}
