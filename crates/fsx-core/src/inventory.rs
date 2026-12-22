// SPDX-License-Identifier: GPL-3.0-only
//! `inventory.list` paging on the executor.
//!
//! A page holds up to [`PAGE`] stacks in slot order and the bag's version.
//! The continuation cursor binds the owner, the query, that version and the
//! last returned slot. A cursor whose version is no longer current is
//! `STALE_CURSOR`: the caller starts a fresh listing, never a mixed one.

use crate::executor::Response;
use crate::outcome::{Fault, Refusal};
use crate::recent::digest16;
use crate::storage::Storage;
use fsx_domain::inventory::{ContainerVersion, MAX_SLOTS};
use fsx_types::{CharacterId, ErrorCode};

/// Stacks per `inventory.list` page.
pub const PAGE: u32 = 16;

/// The owner and query a cursor belongs to.
fn binding(character: &CharacterId) -> String {
    digest16(&format!("inventory.list\u{0}character\u{0}{character}"))
}

/// `v1-<version>-<lastSlot>-<binding>` for this owner, or None.
fn parse_cursor(cursor: &str, binding: &str) -> Option<(ContainerVersion, u32)> {
    let rest = cursor.strip_prefix("v1-")?;
    let (version, rest) = rest.split_once('-')?;
    let (slot, bound) = rest.split_once('-')?;
    if bound != binding {
        return None;
    }
    let version = ContainerVersion::parse(version).ok()?;
    let slot = fsx_types::num::parse_decimal("slot", slot, u64::from(MAX_SLOTS)).ok()?;
    let slot = u32::try_from(slot).ok().filter(|s| *s >= 1)?;
    Some((version, slot))
}

fn stale() -> Response {
    Response::Refused(Refusal::new(
        ErrorCode::StaleCursor,
        "the cursor is not current; start a fresh listing",
    ))
}

/// One page of the character's bag after `cursor`.
pub(crate) fn list<S: Storage>(
    storage: &mut S,
    character: &CharacterId,
    cursor: Option<&str>,
) -> Result<Response, Fault> {
    let binding = binding(character);
    let (expected, after) = match cursor {
        None => (None, 0),
        Some(c) => match parse_cursor(c, &binding) {
            Some((version, slot)) => (Some(version), slot),
            None => return Ok(stale()),
        },
    };
    let page = match storage.inventory_page(character, after, PAGE + 1)? {
        Ok(page) => page,
        Err(r) => return Ok(Response::Refused(r)),
    };
    if expected.is_some_and(|v| v != page.version) {
        return Ok(stale());
    }
    let mut items = page.stacks;
    let next = if items.len() > PAGE as usize {
        items.truncate(PAGE as usize);
        items
            .last()
            .map(|s| format!("v1-{}-{}-{binding}", page.version, s.slot.get()))
    } else {
        None
    };
    Ok(Response::Inventory {
        version: page.version,
        items,
        next,
    })
}
