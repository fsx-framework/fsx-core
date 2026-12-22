// SPDX-License-Identifier: GPL-3.0-only
//! Taking items by item and bag capacity.
//!
//! [`TakeItem`] removes a quantity of one item from a character's bag
//! across slots in one step, in ascending slot order, optionally only
//! instances whose metadata holds every key of a match. [`SetBagLimit`]
//! sets a bag's slot and mass limits, never below what it holds.

use crate::inventory::{Change, ContainerLimits, ContainerVersion, Contents, ItemId, Stack};
use crate::items::{ItemReason, MAX_UNIQUE_GRANT, Metadata};
use fsx_types::{CharacterId, Quantity, ReceiptReason};

/// Command schema versions recorded in receipts.
pub const TAKE_ITEM_VERSION: &str = "1.0";
pub const BAG_LIMIT_VERSION: &str = "1.0";
/// The most units of a unique item one take removes: each instance's ID
/// is in the result, as for a grant.
pub const MAX_UNIQUE_TAKE: u32 = MAX_UNIQUE_GRANT;

fn character_intent(c: Option<&CharacterId>) -> String {
    c.map_or_else(|| "null".into(), |c| format!("\"{}\"", c.as_str()))
}

/// Whether `metadata` holds every key of `pattern` with an equal value.
pub fn matches(pattern: &Metadata, metadata: &Metadata) -> bool {
    match (pattern.value().as_object(), metadata.value().as_object()) {
        (Some(want), Some(have)) => want.iter().all(|(k, v)| have.get(k) == Some(v)),
        _ => false,
    }
}

/// Validated `inventory.takeItem` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TakeItem {
    /// The bag's character; the actor when absent.
    pub character: Option<CharacterId>,
    pub item: ItemId,
    pub quantity: Quantity,
    /// Only instances whose metadata holds every key of this object.
    pub metadata: Option<Metadata>,
    pub reason: ItemReason,
}

impl TakeItem {
    /// The canonical tuple: command, schema version, then `characterId`
    /// (`null` for the actor), `itemId, quantity, reason` and the metadata
    /// match (`null` when absent).
    pub fn intent(&self) -> String {
        format!(
            "[\"inventory.takeItem\",\"{TAKE_ITEM_VERSION}\",{},\"{}\",{},\"{}\",{}]",
            character_intent(self.character.as_ref()),
            self.item.as_str(),
            self.quantity.get(),
            self.reason.as_str(),
            self.metadata.as_ref().map_or("null", Metadata::as_str)
        )
    }

    /// Plan the removal from the stacks of the item that `eligible`
    /// admits (a unique one only if its instance matches), in ascending
    /// slot order: `OUT_OF_STOCK` when they hold too few units, and
    /// `LIMIT_EXCEEDED` for more than [`MAX_UNIQUE_TAKE`] instances.
    pub fn plan(
        &self,
        bag: &Contents,
        eligible: impl Fn(&Stack) -> bool,
    ) -> Result<Vec<Change>, ReceiptReason> {
        let mut left = self.quantity.get();
        let mut plan = Vec::new();
        for s in bag.stacks() {
            if left == 0 {
                break;
            }
            if s.item != self.item || !eligible(s) {
                continue;
            }
            let take = s.quantity.min(left);
            plan.push(Change {
                slot: s.slot,
                item: s.item.clone(),
                before: s.quantity,
                after: s.quantity - take,
                instance: s.instance.clone(),
            });
            left -= take;
        }
        if left > 0 {
            return Err(ReceiptReason::OutOfStock);
        }
        let instances = plan.iter().filter(|c| c.instance.is_some()).count();
        if instances > MAX_UNIQUE_TAKE as usize {
            return Err(ReceiptReason::LimitExceeded);
        }
        Ok(plan)
    }
}

/// Validated `inventory.setBagLimit` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetBagLimit {
    /// The bag's character; the actor when absent.
    pub character: Option<CharacterId>,
    pub limits: ContainerLimits,
}

impl SetBagLimit {
    pub fn intent(&self) -> String {
        format!(
            "[\"inventory.setBagLimit\",\"{BAG_LIMIT_VERSION}\",{},{},{}]",
            character_intent(self.character.as_ref()),
            self.limits.slot_limit(),
            self.limits.mass_limit_g()
        )
    }

    /// The bag's next version, or `LIMIT_EXCEEDED` when a stack sits past
    /// the new slot limit or the contents weigh more than the new mass
    /// limit.
    pub fn plan(
        &self,
        bag: &Contents,
        version: ContainerVersion,
    ) -> Result<ContainerVersion, ReceiptReason> {
        let past = bag
            .stacks()
            .iter()
            .any(|s| s.slot.get() > self.limits.slot_limit());
        if past || bag.mass_g() > u64::from(self.limits.mass_limit_g()) {
            return Err(ReceiptReason::LimitExceeded);
        }
        version.next().ok_or(ReceiptReason::LimitExceeded)
    }
}
