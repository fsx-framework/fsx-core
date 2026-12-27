// SPDX-License-Identifier: GPL-3.0-only
//! Domain invariants. Functions here take validated facts and return a
//! bounded plan or a typed refusal. No storage, clock, randomness or I/O:
//! those are injected at the boundary.

pub mod admin;
pub mod container_items;
pub mod containers;
pub mod data;
pub mod economy;
pub mod group_policy;
pub mod groups;
pub mod identity;
pub mod inventory;
pub mod items;
pub mod items_ext;
pub mod joint;
pub mod moderation;
pub mod money;
pub mod money_any;
pub mod profile;
pub mod session;
pub mod shop;
pub mod stashes;
pub mod status;
pub mod vehicles;
pub mod vehicles_ext;
