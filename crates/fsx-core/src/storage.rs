// SPDX-License-Identifier: GPL-3.0-only
//! The storage interface the executor drives. `fsx-storage` implements it;
//! the core never imports a concrete driver.
//!
//! Every method runs on the executor thread, one at a time. Each durable
//! method is one transaction that follows the ordered operation algorithm:
//! receipt lookup first, era check, then business rules, one sequence per new
//! terminal outcome, commit once.

use crate::containers::{ContainerEvent, ContainerPage, DropView};
use crate::money::{
    HistoryEntry, InvoiceRole, InvoiceView, MoneyCall, MoneyOutcome, PayrollCandidate,
    PayrollOutcome,
};
use crate::outcome::{Answer, Fault, Refusal};
use fsx_domain::container_items::{GrantTo, TakeFrom};
use fsx_domain::containers::StashId;
use fsx_domain::containers::{ContainerRef, DropId, DropStack, GiveStack, TransferStack};
use fsx_domain::economy::{Transfer, WalletState};
use fsx_domain::groups::{
    AssignGroup, Grade, GroupId, GroupType, Label, ManageAny, RemoveGroup, SetPrimary,
};
use fsx_domain::identity::{CreateCharacter, DisplayName, Identifier, Slot};
use fsx_domain::inventory::{ContainerSlot, ContainerVersion, ItemId, MoveStack};
use fsx_domain::items::{GrantItems, ItemInstanceId, Metadata, SetMetadata, TakeItems};
use fsx_domain::items_ext::{SetBagLimit, TakeItem};
use fsx_domain::joint::{JointAccountId, SetPayroll};
use fsx_domain::money::AccountKind;
use fsx_domain::shop::{OfferId, Purchase, Terms};
use fsx_domain::stashes::{DefineStash, RemoveStash};
use fsx_domain::status::{AdjustStatus, StatusId, UseItem};
use fsx_domain::vehicles::{
    RegisterVehicle, SetKeys, SetProps, SetStored, TransferVehicle, Vehicle, VehicleId,
};
use fsx_domain::vehicles_ext::{Deregister, RegisterAny, RegisterBudget, SetPlate, TransferAny};
use fsx_types::{AccountId, CharacterId, EraId, ErrorCode, OperationId, ResourceName};
use std::collections::BTreeMap;

/// The stable actor a receipt is scoped to: the account during selection,
/// the character during gameplay, or the resource itself for a resource-level
/// write.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Actor {
    Account(AccountId),
    Character(CharacterId),
    Resource(ResourceActor),
}

/// The reserved actor of a resource-level write: kind `account` with the
/// ID `resource:<name>`, as payroll and drop closing reserve theirs (a
/// colon is never part of an account ID), so the operation keys need no
/// new actor kind.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ResourceActor(String);

impl ResourceActor {
    pub fn of(resource: &ResourceName) -> ResourceActor {
        ResourceActor(format!("resource:{}", resource.as_str()))
    }
}

impl Actor {
    pub fn kind(&self) -> &'static str {
        match self {
            Actor::Account(_) | Actor::Resource(_) => "account",
            Actor::Character(_) => "character",
        }
    }

    pub fn id(&self) -> &str {
        match self {
            Actor::Account(a) => a.as_str(),
            Actor::Character(c) => c.as_str(),
            Actor::Resource(r) => &r.0,
        }
    }
}

/// The entire scoped key of an operation: actor, verified resource and ID.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Scope {
    pub actor: Actor,
    pub resource: ResourceName,
    pub operation: OperationId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CharacterSummary {
    pub id: CharacterId,
    pub slot: Slot,
    pub display_name: DisplayName,
}

/// One durable membership with the labels, type, manager grade and
/// default duty of its current definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Membership {
    pub group: GroupId,
    pub grade: Grade,
    pub label: Label,
    pub grade_label: Label,
    pub kind: GroupType,
    /// `None`: no grade manages the group.
    pub manager_min_grade: Option<Grade>,
    pub default_duty: bool,
}

impl Membership {
    /// The member may manage the group: the job view's `isBoss`.
    pub fn boss(&self) -> bool {
        self.manager_min_grade.is_some_and(|m| self.grade >= m)
    }
}

/// A character's durable group state: memberships ordered by group ID (at
/// most 16) and at most one primary group per type, each one of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GroupState {
    pub memberships: Vec<Membership>,
    pub primaries: std::collections::BTreeMap<GroupType, GroupId>,
}

impl GroupState {
    pub fn membership(&self, group: &GroupId) -> Option<&Membership> {
        self.memberships.iter().find(|m| &m.group == group)
    }

    /// The primary group of type `job`.
    pub fn job_group(&self) -> Option<&GroupId> {
        self.primaries.get(&GroupType::job())
    }

    /// The primary membership of type `job`: the projected job without
    /// duty.
    pub fn job(&self) -> Option<&Membership> {
        self.job_group().and_then(|p| self.membership(p))
    }
}

/// The group's manager grade, if it has one, and its members.
pub type MemberRows = (Option<Grade>, Vec<MemberView>);

/// One member of a group as `groups.members` shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberView {
    pub character: CharacterId,
    pub display_name: DisplayName,
    pub grade: Grade,
}

/// Which members `groups.members` pages: those after `after` in
/// character order, with `name` in their display name when given.
#[derive(Clone, Copy, Debug)]
pub struct MemberQuery<'a> {
    pub group: &'a GroupId,
    /// Lowercase ASCII-folded text the display name must contain.
    pub name: Option<&'a str>,
    pub after: Option<&'a CharacterId>,
    pub limit: usize,
}

fn unsupported() -> Refusal {
    Refusal::new(ErrorCode::Unsupported, "groups are not enabled")
}

/// One stack as `inventory.list` shows it. A unique stack also shows its
/// instance and that instance's metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackView {
    pub slot: ContainerSlot,
    pub item: ItemId,
    pub label: String,
    pub quantity: u32,
    pub instance: Option<(ItemInstanceId, Metadata)>,
}

/// A change to an existing vehicle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VehicleChange {
    Store(SetStored),
    Props(SetProps),
    Transfer(TransferVehicle),
    Keys(SetKeys),
    /// By the resource's grant.
    Plate(SetPlate),
    Deregister(Deregister),
    /// by the resource's grant.
    TransferAny(TransferAny),
}

impl VehicleChange {
    pub fn vehicle(&self) -> &VehicleId {
        match self {
            VehicleChange::Store(c) => &c.vehicle,
            VehicleChange::Props(c) => &c.vehicle,
            VehicleChange::Transfer(c) => &c.vehicle,
            VehicleChange::Keys(c) => &c.vehicle,
            VehicleChange::Plate(c) => &c.vehicle,
            VehicleChange::Deregister(c) => &c.vehicle,
            VehicleChange::TransferAny(c) => &c.vehicle,
        }
    }
}

/// Stacks of a bag above some slot, ascending, with the bag's version at the
/// moment they were read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BagPage {
    pub version: ContainerVersion,
    pub stacks: Vec<StackView>,
}

/// A bag's occupancy for the projected `inventory` field: item details need
/// an explicit paged query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BagSummary {
    pub slots_used: u32,
    pub slot_limit: u32,
    pub mass_g: u64,
    pub mass_limit_g: u32,
}

/// One configured status of a character as the projected `status` field
/// shows it: the stored value and the moment it was stored, which with the
/// decay rate and `active` derive the value at any later moment. Thousandths,
/// milliseconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusValue {
    pub id: StatusId,
    pub value_milli: i64,
    pub max_milli: i64,
    pub decay_milli_per_hour: i64,
    pub as_of_ms: i64,
    /// Decay runs: the character is selected.
    pub active: bool,
}

/// The answer of a storage without the status module.
fn no_status() -> Refusal {
    Refusal::new(ErrorCode::Unsupported, "status is not available")
}

/// The answer of a storage without the inventory module.
fn no_inventory() -> Refusal {
    Refusal::new(ErrorCode::Unsupported, "inventory is not available")
}

/// The answer of a storage without the vehicles module.
fn no_vehicles() -> Refusal {
    Refusal::new(ErrorCode::Unsupported, "vehicles are not available")
}

/// The answer of a storage without account kinds.
fn no_money() -> Refusal {
    Refusal::new(
        ErrorCode::Unsupported,
        "money is not available in this storage",
    )
}

/// The answer of a storage without the shop module.
fn no_shop() -> Refusal {
    Refusal::new(ErrorCode::Unsupported, "the shop is not available")
}

/// Every storage also implements the identity extensions
/// ([`crate::identity::IdentityStorage`]) and identity administration
/// ([`crate::admin::AdminStorage`]), whose methods all have defaults.
pub trait Storage: crate::identity::IdentityStorage + crate::admin::AdminStorage {
    /// Start a group: until [`Storage::group_end`], a commit need not be
    /// durable when its method returns, and the executor releases no result
    /// or event of it. False if this storage does not group.
    fn group_begin(&mut self) -> Result<bool, Fault> {
        Ok(false)
    }

    /// Make every commit of the group durable. After an error their
    /// outcomes are unknown and the executor stops.
    fn group_end(&mut self) -> Result<(), Fault> {
        Ok(())
    }

    /// Find the account bound to `identifier`, or create it as `new_account`.
    /// One unique provider mapping: a concurrent bind cannot create a second
    /// owner. Returns the account and whether it was created.
    fn bind_account(
        &mut self,
        identifier: &Identifier,
        new_account: &AccountId,
        now: i64,
    ) -> Result<Result<(AccountId, bool), Refusal>, Fault>;

    /// The account's active characters in slot order.
    fn characters(&mut self, account: &AccountId) -> Result<Vec<CharacterSummary>, Fault>;

    /// One active character, only if `account` owns it. A character of
    /// another account looks exactly like a missing one.
    fn character(
        &mut self,
        account: &AccountId,
        character: &CharacterId,
    ) -> Result<Option<CharacterSummary>, Fault>;

    /// `character.create` for the selecting account in `scope`.
    fn create_character(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &CreateCharacter,
        new_character: &CharacterId,
        now: i64,
    ) -> Result<Answer, Fault>;

    /// `operation.get`: the authorized terminal record, `NO_RECEIPT` for an
    /// unseen ID in the open era, or `HISTORY_UNAVAILABLE`. Writes nothing.
    fn get(&mut self, scope: &Scope, era: &EraId) -> Result<Answer, Fault>;

    /// `operation.resolve`: the existing record, or a recorded cancellation
    /// for an unseen ID in the open era.
    fn resolve(&mut self, scope: &Scope, era: &EraId, now: i64) -> Result<Answer, Fault>;

    /// `operation.recent`: up to `limit` terminal receipts of this actor and
    /// resource, newest first, with sequences below `before` when given.
    fn recent(
        &mut self,
        actor: &Actor,
        resource: &ResourceName,
        before: Option<u64>,
        limit: u32,
    ) -> Result<Vec<crate::outcome::Receipt>, Fault>;

    /// `money.transfer` from the ready character in `scope`:
    /// debit its wallet and credit the recipient in one balanced ledger
    /// transaction, or record the first business refusal.
    fn transfer(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &Transfer,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, now);
        Ok(Err(Refusal::new(
            ErrorCode::Unsupported,
            "money is not available in this storage",
        )))
    }

    /// The character's current balance in the configured currency. Writes
    /// nothing; a character without a wallet holds zero.
    fn balance(&mut self, character: &CharacterId) -> Result<Result<WalletState, Refusal>, Fault> {
        let _ = character;
        Ok(Err(Refusal::new(
            ErrorCode::Unsupported,
            "money is not available in this storage",
        )))
    }

    /// The character's memberships and primary group. `UNSUPPORTED` when
    /// the groups module is disabled.
    fn group_state(
        &mut self,
        character: &CharacterId,
    ) -> Result<Result<GroupState, Refusal>, Fault> {
        let _ = character;
        Ok(Err(unsupported()))
    }

    /// `groups.assign` by the ready character in `scope`.
    fn assign_group(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &AssignGroup,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, now);
        Ok(Err(unsupported()))
    }

    /// `groups.remove` by the ready character in `scope`. Clears the
    /// target's primary group if it was this one.
    fn remove_group(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &RemoveGroup,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, now);
        Ok(Err(unsupported()))
    }

    /// `groups.setPrimary` for the ready character in `scope`: the primary
    /// of the group's type.
    fn set_primary_group(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &SetPrimary,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, now);
        Ok(Err(unsupported()))
    }

    /// A staff change for the resource in `scope`, on any character, with its
    /// reason in the journal.
    fn manage_group_any(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &ManageAny,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, now);
        Ok(Err(unsupported()))
    }

    /// Up to `limit` active members of a group in character order, with
    /// the group's manager grade, if it has one. Writes nothing. `INVALID_ARGUMENT` for a
    /// group that is not defined.
    fn group_members(
        &mut self,
        query: MemberQuery<'_>,
    ) -> Result<Result<MemberRows, Refusal>, Fault> {
        let _ = query;
        Ok(Err(unsupported()))
    }

    /// Whether the view projects `primaries`: only when group types are
    /// configured, so other worlds' views are unchanged.
    fn projects_primaries(&self) -> bool {
        false
    }

    /// `inventory.list`: up to `limit` stacks of the character's bag with
    /// slots above `after`, in slot order, and the bag's current version.
    /// Writes nothing.
    fn inventory_page(
        &mut self,
        character: &CharacterId,
        after: u32,
        limit: u32,
    ) -> Result<Result<BagPage, Refusal>, Fault> {
        let _ = (character, after, limit);
        Ok(Err(no_inventory()))
    }

    /// The occupancy of the character's bag for its projected view. Writes
    /// nothing. `UNSUPPORTED` when the inventory module is disabled.
    fn bag_summary(
        &mut self,
        character: &CharacterId,
    ) -> Result<Result<BagSummary, Refusal>, Fault> {
        let _ = character;
        Ok(Err(no_inventory()))
    }

    /// `inventory.move` inside the bag of the ready character in `scope`.
    fn inventory_move(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &MoveStack,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, now);
        Ok(Err(no_inventory()))
    }

    /// `inventory.use` by the ready character in `scope`: remove the item's
    /// `consume` units and apply its status effects in one transaction.
    /// `now_ms` stamps the status values.
    fn use_item(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &UseItem,
        now_ms: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, now_ms);
        Ok(Err(no_inventory()))
    }

    /// `status.adjust` for the ready character in `scope`: a signed delta,
    /// clamped, durable and audited.
    fn adjust_status(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &AdjustStatus,
        now_ms: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, now_ms);
        Ok(Err(no_status()))
    }

    /// The character's configured statuses, ordered by ID, for its
    /// projected view. Writes nothing. `UNSUPPORTED` when the status module
    /// is disabled.
    fn status_values(
        &mut self,
        character: &CharacterId,
    ) -> Result<Result<Vec<StatusValue>, Refusal>, Fault> {
        let _ = character;
        Ok(Err(no_status()))
    }

    /// The character was selected: resume decay from its stored values at
    /// `now_ms`. Idempotent for a character already selected. Nothing
    /// without the status module.
    fn status_select(&mut self, character: &CharacterId, now_ms: i64) -> Result<(), Fault> {
        let _ = (character, now_ms);
        Ok(())
    }

    /// The character's selection ended (logout, an abandoned load, a
    /// dropped session or a stopping core): store the values derived at
    /// `now_ms` and stop decay. Idempotent.
    fn status_release(&mut self, character: &CharacterId, now_ms: i64) -> Result<(), Fault> {
        let _ = (character, now_ms);
        Ok(())
    }

    /// `shop.offer`: the active terms of `offer`, or none if it is not
    /// active. Writes nothing.
    fn shop_offer(&mut self, offer: &OfferId) -> Result<Result<Option<Terms>, Refusal>, Fault> {
        let _ = offer;
        Ok(Err(no_shop()))
    }

    /// `shop.purchase` by the ready character in `scope`. `duty` is the group
    /// the buyer is on duty for, if any.
    fn purchase(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &Purchase,
        duty: Option<&GroupId>,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, duty, now);
        Ok(Err(no_shop()))
    }

    /// `inventory.list` of `container` as `character` sees it: its own bag,
    /// a shared stash or its own per-character stash, or a drop. Up to
    /// `limit` stacks with slots above `after`, the container's version and
    /// limits. A stash's group policy is checked against the character's
    /// grade and `duty` (`POLICY_DENIED`). A per-character stash not created
    /// yet is empty at version 0; a closed drop, or one past its expiry at
    /// `now`, is empty and closed. An
    /// unknown stash or drop is `INVALID_ARGUMENT`. Writes nothing.
    fn container_page(
        &mut self,
        character: &CharacterId,
        container: &ContainerRef,
        duty: Option<&GroupId>,
        after: u32,
        limit: u32,
        now: i64,
    ) -> Result<Result<ContainerPage, Refusal>, Fault> {
        let _ = (character, container, duty, after, limit, now);
        Ok(Err(no_inventory()))
    }

    /// `inventory.transfer` by the ready character in `scope`. Returns the
    /// answer and, for a new commit, every stash and drop it changed.
    fn inventory_transfer(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &TransferStack,
        duty: Option<&GroupId>,
        now: i64,
    ) -> Result<(Answer, Vec<ContainerEvent>), Fault> {
        let _ = (scope, era, input, duty, now);
        Ok((Err(no_inventory()), Vec::new()))
    }

    /// `inventory.drop` by the ready character in `scope`, opening `drop`
    /// (a fresh ID; a retry answers with the stored one). `UNSUPPORTED`
    /// without drop settings.
    fn inventory_drop(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &DropStack,
        drop: &DropId,
        now: i64,
    ) -> Result<(Answer, Vec<ContainerEvent>), Fault> {
        let _ = (scope, era, input, drop, now);
        Ok((Err(no_inventory()), Vec::new()))
    }

    /// `inventory.give` by the ready character in `scope`. `live` tells
    /// whether the recipient is selected in a live session now.
    fn inventory_give(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &GiveStack,
        live: bool,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, live, now);
        Ok(Err(no_inventory()))
    }

    /// `inventory.drops`: up to `limit` open, unexpired drops with IDs above
    /// `after`, in ID order. Writes nothing.
    fn drops_page(
        &mut self,
        after: Option<&DropId>,
        limit: u32,
        now: i64,
    ) -> Result<Result<Vec<DropView>, Refusal>, Fault> {
        let _ = (after, limit, now);
        Ok(Err(no_inventory()))
    }

    /// Close drops whose expiry is at or before `now`, each in its own
    /// transaction with recorded removals: `only` that drop if given,
    /// otherwise up to `limit` in expiry order. Returns the closed drops.
    fn expire_drops(
        &mut self,
        era: &EraId,
        now: i64,
        only: Option<&DropId>,
        limit: u32,
    ) -> Result<Vec<ContainerEvent>, Fault> {
        let _ = (era, now, only, limit);
        Ok(Vec::new())
    }

    /// What is left of `resource`'s hourly `budget` for `item`.
    fn items_left(
        &mut self,
        resource: &ResourceName,
        item: &fsx_domain::inventory::ItemId,
        budget: u32,
        now: i64,
    ) -> Result<u32, Fault> {
        let _ = (resource, item, budget, now);
        Ok(0)
    }

    /// Units of each item `resource` granted within the hour before `now`.
    fn items_spent(
        &mut self,
        resource: &ResourceName,
        now: i64,
    ) -> Result<BTreeMap<String, u64>, Fault> {
        let _ = (resource, now);
        Ok(BTreeMap::new())
    }

    /// `inventory.grant` by the ready character in `scope`:
    /// issue into a character's bag under the resource's hourly `budget`
    /// for the item (`BUDGET_EXCEEDED` beyond it).
    fn grant_items(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &GrantItems,
        budget: u32,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, budget, now);
        Ok(Err(no_inventory()))
    }

    /// `inventory.take` by the ready character in `scope`: remove units
    /// from a slot of a character's bag with a removal movement.
    fn take_items(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &TakeItems,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, now);
        Ok(Err(no_inventory()))
    }

    /// `inventory.setMetadata` by the ready character in `scope`.
    fn set_metadata(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &SetMetadata,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, now);
        Ok(Err(no_inventory()))
    }

    /// `vehicle.list`: up to `limit` vehicles the character owns or holds a
    /// key to, with IDs above `after`, in ID order. Writes nothing.
    fn vehicles_page(
        &mut self,
        character: &CharacterId,
        after: Option<&VehicleId>,
        limit: u32,
    ) -> Result<Result<Vec<Vehicle>, Refusal>, Fault> {
        let _ = (character, after, limit);
        Ok(Err(no_vehicles()))
    }

    /// `vehicle.get` by ID or plate. Writes nothing.
    fn vehicle(
        &mut self,
        by: &crate::vehicles::VehicleLookup,
    ) -> Result<Result<Option<Vehicle>, Refusal>, Fault> {
        let _ = by;
        Ok(Err(no_vehicles()))
    }

    /// `vehicle.register` by the ready character in `scope`, under the
    /// resource's hourly `budget`. Returns the answer and,
    /// for a new commit, the vehicle's `vehicle.changed` event.
    fn register_vehicle(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &RegisterVehicle,
        budget: RegisterBudget,
        now: i64,
    ) -> Result<(Answer, Vec<crate::vehicles::VehicleEvent>), Fault> {
        let _ = (scope, era, input, budget, now);
        Ok((Err(no_vehicles()), Vec::new()))
    }

    /// `vehicle.registerAny`, resource-level, under the same
    /// budgets.
    fn register_vehicle_any(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &RegisterAny,
        budget: RegisterBudget,
        now: i64,
    ) -> Result<(Answer, Vec<crate::vehicles::VehicleEvent>), Fault> {
        let _ = (scope, era, input, budget, now);
        Ok((Err(no_vehicles()), Vec::new()))
    }

    /// `vehicle.setStored`, `setProps`, `transfer` and `setKeys` by the
    /// ready character in `scope`. `store_any` is the resource's
    /// `vehicle.store_any` grant.
    fn change_vehicle(
        &mut self,
        scope: &Scope,
        era: &EraId,
        change: &VehicleChange,
        store_any: bool,
        now: i64,
    ) -> Result<(Answer, Vec<crate::vehicles::VehicleEvent>), Fault> {
        let _ = (scope, era, change, store_any, now);
        Ok((Err(no_vehicles()), Vec::new()))
    }

    /// The character's balance in every configured account kind, ordered
    /// by kind, for its projected `accounts` field. Writes nothing; a kind
    /// without a wallet holds zero.
    fn accounts(
        &mut self,
        character: &CharacterId,
    ) -> Result<Result<Vec<(AccountKind, i64)>, Refusal>, Fault> {
        let _ = character;
        Ok(Err(no_money()))
    }

    /// A durable money call by the ready character in `scope`: one
    /// transaction, and for a new commit the views it changed and the
    /// events it raised.
    fn money_call(
        &mut self,
        scope: &Scope,
        era: &EraId,
        call: &MoneyCall,
        now: i64,
    ) -> Result<MoneyOutcome, Fault> {
        let _ = (scope, era, call, now);
        Ok(MoneyOutcome::only(Err(no_money())))
    }

    /// `money.history`: up to `limit` of the character's ledger entries,
    /// in `kind` only if given, newest first, before `(sequence, line)`
    /// when given. Writes nothing.
    fn money_history(
        &mut self,
        character: &CharacterId,
        kind: Option<&AccountKind>,
        before: Option<(u64, u32)>,
        limit: u32,
    ) -> Result<Result<Vec<HistoryEntry>, Refusal>, Fault> {
        let _ = (character, kind, before, limit);
        Ok(Err(no_money()))
    }

    /// `money.groupBalance` for the character: the group account's balance
    /// and currency, `POLICY_DENIED` below its minimum grade. Writes
    /// nothing.
    fn group_balance(
        &mut self,
        character: &CharacterId,
        group: &GroupId,
    ) -> Result<Result<(i64, fsx_domain::economy::Currency), Refusal>, Fault> {
        let _ = (character, group);
        Ok(Err(no_money()))
    }

    /// `money.balanceAny`: the balances of a character, online or not, or
    /// of a group account. Writes nothing.
    fn holder_balances(
        &mut self,
        holder: &fsx_domain::money_any::MoneyHolder,
    ) -> Result<Result<crate::money::HolderBalances, Refusal>, Fault> {
        let _ = holder;
        Ok(Err(no_money()))
    }

    /// `invoice.list`: up to `limit` of the character's received or sent
    /// invoices, newest first, created before `before` when given.
    fn invoices(
        &mut self,
        character: &CharacterId,
        role: InvoiceRole,
        before: Option<u64>,
        limit: u32,
    ) -> Result<Result<Vec<InvoiceView>, Refusal>, Fault> {
        let _ = (character, role, before, limit);
        Ok(Err(no_money()))
    }

    /// Run payroll for the interval starting at `interval_start_ms`, once
    /// ever, for the selected `candidates`: one durable operation, one
    /// ledger transaction per payment. Nothing when the interval already
    /// ran or nobody is owed anything.
    fn run_payroll(
        &mut self,
        era: &EraId,
        interval_start_ms: i64,
        candidates: &[PayrollCandidate],
        now: i64,
    ) -> Result<PayrollOutcome, Fault> {
        let _ = (era, interval_start_ms, candidates, now);
        Ok(PayrollOutcome::default())
    }

    /// The configured payroll settings, if payroll runs at all.
    fn payroll_settings(&self) -> Option<fsx_domain::money::PayrollSettings> {
        None
    }

    /// `inventory.takeItem`: units of one item across the bag's slots, in one
    /// transaction.
    fn take_item(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &TakeItem,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, now);
        Ok(Err(no_inventory()))
    }

    /// `inventory.setBagLimit`.
    fn set_bag_limit(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &SetBagLimit,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, now);
        Ok(Err(no_inventory()))
    }

    /// `stash.define` by the scope's resource, holding at most `limit`
    /// live runtime stashes.
    fn define_stash(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &DefineStash,
        limit: u32,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, limit, now);
        Ok(Err(no_inventory()))
    }

    /// `stash.remove` by the scope's resource.
    fn remove_stash(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &RemoveStash,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, now);
        Ok(Err(no_inventory()))
    }

    /// `inventory.listContainer`: a page of a runtime stash
    /// `resource` defined or of a vehicle's part.
    fn resource_container_page(
        &mut self,
        resource: &ResourceName,
        container: &ContainerRef,
        after: u32,
        limit: u32,
        now: i64,
    ) -> Result<Result<ContainerPage, Refusal>, Fault> {
        let _ = (resource, container, after, limit, now);
        Ok(Err(no_inventory()))
    }

    /// `inventory.grantTo`, resource-level, under the
    /// resource's hourly `budget` for the item. Returns the answer and, for
    /// a new commit, the container's event.
    fn grant_to_container(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &GrantTo,
        budget: u32,
        now: i64,
    ) -> Result<(Answer, Vec<ContainerEvent>), Fault> {
        let _ = (scope, era, input, budget, now);
        Ok((Err(no_inventory()), Vec::new()))
    }

    /// `inventory.takeFrom`, resource-level.
    fn take_from_container(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &TakeFrom,
        now: i64,
    ) -> Result<(Answer, Vec<ContainerEvent>), Fault> {
        let _ = (scope, era, input, now);
        Ok((Err(no_inventory()), Vec::new()))
    }

    /// The defining resource of a live runtime stash; `None` for a
    /// configured or unknown one.
    fn runtime_stash_owner(&mut self, stash: &StashId) -> Result<Option<String>, Fault> {
        let _ = stash;
        Ok(None)
    }

    /// Vehicles of one owner, or every vehicle out, in ID order after
    /// `after`.
    fn vehicles_by(
        &mut self,
        query: &crate::vehicles::VehicleQuery,
        after: Option<&VehicleId>,
        limit: u32,
    ) -> Result<Result<Vec<Vehicle>, Refusal>, Fault> {
        let _ = (query, after, limit);
        Ok(Err(no_vehicles()))
    }

    /// `money.setPayroll`, resource-level.
    fn set_payroll(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &SetPayroll,
        now: i64,
    ) -> Result<Answer, Fault> {
        let _ = (scope, era, input, now);
        Ok(Err(no_money()))
    }

    /// The actor's joint accounts, or one of them with its members.
    fn joint_accounts(
        &mut self,
        character: &CharacterId,
        one: Option<&JointAccountId>,
    ) -> Result<Result<Vec<crate::money::JointView>, Refusal>, Fault> {
        let _ = (character, one);
        Ok(Err(no_money()))
    }

    /// One page of a joint account's entries for a member, newest first.
    fn joint_history(
        &mut self,
        character: &CharacterId,
        account: &JointAccountId,
        before: Option<(u64, u32)>,
        limit: u32,
    ) -> Result<Result<Vec<HistoryEntry>, Refusal>, Fault> {
        let _ = (character, account, before, limit);
        Ok(Err(no_money()))
    }

    /// The sequence of the newest ledger transaction (0 for none).
    fn ledger_head(&mut self) -> Result<u64, Fault> {
        Ok(0)
    }

    /// Each posting to a character, group or joint account wallet in a
    /// ledger transaction after sequence `after`, in order, with the
    /// balance right after it (`money.changed`).
    fn money_changes(&mut self, after: u64) -> Result<Vec<crate::money::MoneyChange>, Fault> {
        let _ = after;
        Ok(Vec::new())
    }
}
