// SPDX-License-Identifier: GPL-3.0-only
//! Items in a container of the calling resource:
//! `inventory.grantTo` and `inventory.takeFrom`, resource-level.
//!
//! The container is a runtime stash the resource defined, or a registered
//! vehicle's trunk or glovebox. No character is involved, so the bag and
//! drops are never such a container.

use crate::containers::ContainerRef;
use crate::inventory::{Change, ContainerSlot, Contents, Stack};
use crate::items::{GrantItems, Metadata};
use crate::items_ext::TakeItem;
use fsx_types::ReceiptReason;

/// Command schema versions recorded in receipts.
pub const GRANT_TO_VERSION: &str = "1.0";
pub const TAKE_FROM_VERSION: &str = "1.0";

/// Whether a resource-level call may name `container`.
pub fn resource_container(container: &ContainerRef) -> bool {
    matches!(
        container,
        ContainerRef::Stash(_) | ContainerRef::Vehicle(..)
    )
}

/// Validated `inventory.grantTo` input. `items` names no character.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantTo {
    pub container: ContainerRef,
    pub items: GrantItems,
}

impl GrantTo {
    /// The canonical tuple: command, schema version, then `container,
    /// itemId, quantity, metadata` (`null` when absent) and `reason`.
    pub fn intent(&self) -> String {
        format!(
            "[\"inventory.grantTo\",\"{GRANT_TO_VERSION}\",{},\"{}\",{},{},\"{}\"]",
            self.container.intent(),
            self.items.item.as_str(),
            self.items.quantity.get(),
            self.items
                .metadata
                .as_ref()
                .map_or("null", Metadata::as_str),
            self.items.reason.as_str()
        )
    }
}

/// Validated `inventory.takeFrom` input. `items` names no character.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TakeFrom {
    pub container: ContainerRef,
    pub items: TakeItem,
    /// Only this slot; every slot when absent.
    pub slot: Option<ContainerSlot>,
}

impl TakeFrom {
    /// The canonical tuple: command, schema version, then `container,
    /// itemId, quantity, reason`, the metadata match and `slot` (`null`
    /// when absent).
    pub fn intent(&self) -> String {
        format!(
            "[\"inventory.takeFrom\",\"{TAKE_FROM_VERSION}\",{},\"{}\",{},\"{}\",{},{}]",
            self.container.intent(),
            self.items.item.as_str(),
            self.items.quantity.get(),
            self.items.reason.as_str(),
            self.items
                .metadata
                .as_ref()
                .map_or("null", Metadata::as_str),
            self.slot
                .map_or_else(|| "null".into(), |s| s.get().to_string())
        )
    }

    /// As [`TakeItem::plan`], from the one slot when it is given.
    pub fn plan(
        &self,
        contents: &Contents,
        eligible: impl Fn(&Stack) -> bool,
    ) -> Result<Vec<Change>, ReceiptReason> {
        self.items.plan(contents, |s| {
            self.slot.is_none_or(|slot| slot == s.slot) && eligible(s)
        })
    }
}
