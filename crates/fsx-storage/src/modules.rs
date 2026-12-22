// SPDX-License-Identifier: GPL-3.0-only
//! Gameplay modules behind the identity kernel. Each module owns its tables
//! (its own migration) and its storage code in its own file; this file only
//! wires the hooks the kernel calls.
//!
//! Migration numbers are reserved per module so parallel work never
//! collides: 3 groups, 4 economy, 5 inventory, 6 shop. 7 is the kernel's
//! receipt retention step (era pruning) and 8 the kernel's operator names
//! on offline grants. 9 is the inventory's stashes and ground drops, with
//! the CONTAINER_CLOSED receipt reason. The status module's number (10) is
//! `migrate::STATUS_MIGRATION`, the identity extensions'
//! `migrate::IDENTITY_EXT_MIGRATION`, and unique items, vehicles and grant
//! budgets `migrate::ITEMS_VEHICLES_MIGRATION`.

use crate::tx::Transaction;
use fsx_core::outcome::Fault;
use fsx_types::CharacterId;

/// Which optional modules are enabled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Enabled {
    pub groups: bool,
    pub economy: bool,
    pub inventory: bool,
    pub shop: bool,
    pub status: bool,
    pub vehicles: bool,
}

impl Enabled {
    pub fn from_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Enabled {
        let mut e = Enabled::default();
        for n in names {
            match n {
                "groups" => e.groups = true,
                "economy" => e.economy = true,
                "inventory" => e.inventory = true,
                "shop" => e.shop = true,
                "status" => e.status = true,
                "vehicles" => e.vehicles = true,
                _ => {}
            }
        }
        e
    }
}

/// Runs inside the `character.create` transaction, after the character row.
/// Each enabled module creates what a new character owns (a zero wallet, an
/// empty bag) so the character is whole or absent.
pub(crate) fn on_character_created(
    tx: &Transaction<'_>,
    enabled: &Enabled,
    economy: Option<&crate::economy::Settings>,
    character: &CharacterId,
    now: i64,
) -> Result<(), Fault> {
    let _ = (tx, character, now);
    if enabled.economy {
        let settings = economy.ok_or_else(|| {
            Fault::Integrity("the economy module is enabled without its settings".into())
        })?;
        crate::economy::open_wallet(tx, character, settings, now)?;
    }
    if enabled.inventory {
        crate::inventory::open_bag(tx, character, now)?;
    }
    if enabled.status {
        crate::status::open_values(tx, character, now)?;
    }
    Ok(())
}
