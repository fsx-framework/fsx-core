// SPDX-License-Identifier: GPL-3.0-only
//! Stashes, ground drops and giving on the executor: the values storage
//! returns, the `inventory.container` event, and the paging of
//! `inventory.list` for any container and of `inventory.drops`.
//!
//! A container page's cursor binds the actor, the container, its version
//! and the last returned slot, like a bag's: a cursor whose version is no
//! longer current is `STALE_CURSOR`. The open-drop listing is ordered by
//! drop ID and continues after the last returned ID; drops opened or closed
//! between pages shift the listing, so a resource follows
//! `inventory.container` for changes instead of rereading.

use crate::executor::Response;
use crate::outcome::{Fault, Refusal};
use crate::recent::digest16;
use crate::storage::{StackView, Storage};
use fsx_domain::containers::{Bucket, ContainerRef, DropId, Position, SeenVersion, StashId};
use fsx_domain::groups::GroupId;
use fsx_domain::inventory::{ContainerVersion, MAX_SLOTS};
use fsx_domain::vehicles::{VehicleId, VehiclePart};
use fsx_types::{CharacterId, ErrorCode, ResourceName};
use serde_json::{Value, json};

/// Stacks per container page and drops per `inventory.drops` page.
pub const PAGE: u32 = 16;

/// A stash or drop as `inventory.container` names it: per-character stashes
/// carry their character.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ContainerKey {
    Stash {
        id: StashId,
        character: Option<CharacterId>,
        /// The resource that defined a runtime stash; `None`
        /// for a configured one.
        definer: Option<ResourceName>,
    },
    Drop(DropId),
    /// A vehicle's trunk or glovebox.
    Vehicle(VehicleId, VehiclePart),
}

impl ContainerKey {
    /// The event's `container` value.
    pub fn to_json(&self) -> Value {
        match self {
            ContainerKey::Stash {
                id,
                character,
                definer,
            } => {
                let mut v = json!({"kind": "stash", "id": id.as_str()});
                if let Some(c) = character {
                    v["characterId"] = c.as_str().into();
                }
                if let Some(r) = definer {
                    v["resource"] = r.as_str().into();
                }
                v
            }
            ContainerKey::Drop(d) => json!({"kind": "drop", "id": d.as_str()}),
            ContainerKey::Vehicle(v, p) => {
                json!({"kind": "vehicle", "id": v.as_str(), "part": p.as_str()})
            }
        }
    }
}

/// One changed stash or drop, after commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerEvent {
    pub key: ContainerKey,
    pub version: ContainerVersion,
    pub closed: bool,
    /// A drop that has just opened: where it lies.
    pub opened: Option<(Position, Bucket)>,
}

impl ContainerEvent {
    /// The wire form inside a `containers` frame.
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "container": self.key.to_json(),
            "version": self.version.to_string(),
            "closed": self.closed,
        });
        if let Some((p, b)) = &self.opened {
            v["position"] = position_json(p);
            v["bucket"] = b.get().into();
        }
        v
    }
}

/// A position on the wire: canonical decimal metres per axis.
pub fn position_json(p: &Position) -> Value {
    json!({"x": p.x.to_string(), "y": p.y.to_string(), "z": p.z.to_string()})
}

/// What `inventory.list` shows of a container besides its stacks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerPage {
    pub kind: &'static str,
    /// The configured label of a stash; bags, drops and vehicles have none.
    pub label: Option<String>,
    pub slot_limit: u32,
    pub mass_limit_g: u32,
    pub closed: bool,
    /// `0` for a per-character stash not created yet.
    pub version: SeenVersion,
    /// Stacks above the requested slot, ascending.
    pub stacks: Vec<StackView>,
}

/// One open drop in `inventory.drops`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DropView {
    pub id: DropId,
    pub position: Position,
    pub bucket: Bucket,
    pub version: ContainerVersion,
    pub used_slots: u32,
    pub mass_g: u64,
    /// Unix seconds; `None`: never.
    pub expires_at: Option<i64>,
}

impl DropView {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id.as_str(),
            "position": position_json(&self.position),
            "bucket": self.bucket.get(),
            "version": self.version.to_string(),
            "usedSlots": self.used_slots,
            "massG": self.mass_g,
            "expiresAt": self.expires_at,
        })
    }
}

fn stale() -> Response {
    Response::Refused(Refusal::new(
        ErrorCode::StaleCursor,
        "the cursor is not current; start a fresh listing",
    ))
}

/// The actor, container and query a container cursor belongs to.
fn binding(character: &CharacterId, container: &ContainerRef) -> String {
    bound("inventory.list", character.as_str(), container)
}

fn bound(listing: &str, reader: &str, container: &ContainerRef) -> String {
    digest16(&format!(
        "{listing}\u{0}{reader}\u{0}{}\u{0}{}{}",
        container.kind(),
        container.id().unwrap_or(""),
        container
            .part()
            .map_or(String::new(), |p| format!("\u{0}{}", p.as_str()))
    ))
}

/// `v1-<version>-<lastSlot>-<binding>` for this binding, or None.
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

/// One page of `container` for `character` after `cursor`.
pub(crate) fn list<S: Storage>(
    storage: &mut S,
    character: &CharacterId,
    container: &ContainerRef,
    duty: Option<&GroupId>,
    cursor: Option<&str>,
    now: i64,
) -> Result<Response, Fault> {
    paged(&binding(character, container), cursor, |after| {
        storage.container_page(character, container, duty, after, PAGE + 1, now)
    })
}

/// One page of `container` for `resource` itself.
pub(crate) fn list_own<S: Storage>(
    storage: &mut S,
    resource: &ResourceName,
    container: &ContainerRef,
    cursor: Option<&str>,
    now: i64,
) -> Result<Response, Fault> {
    let binding = bound("inventory.listContainer", resource.as_str(), container);
    paged(&binding, cursor, |after| {
        storage.resource_container_page(resource, container, after, PAGE + 1, now)
    })
}

/// The page after `cursor`; `read` answers one stack more than a page.
fn paged(
    binding: &str,
    cursor: Option<&str>,
    read: impl FnOnce(u32) -> Result<Result<ContainerPage, Refusal>, Fault>,
) -> Result<Response, Fault> {
    let (expected, after) = match cursor {
        None => (None, 0),
        Some(c) => match parse_cursor(c, binding) {
            Some((version, slot)) => (Some(version), slot),
            None => return Ok(stale()),
        },
    };
    let mut page = match read(after)? {
        Ok(page) => page,
        Err(r) => return Ok(Response::Refused(r)),
    };
    if expected.is_some_and(|v| v.get() != page.version.get()) {
        return Ok(stale());
    }
    let next = if page.stacks.len() > PAGE as usize {
        page.stacks.truncate(PAGE as usize);
        page.stacks
            .last()
            .map(|s| format!("v1-{}-{}-{binding}", page.version, s.slot.get()))
    } else {
        None
    };
    Ok(Response::Container { page, next })
}

/// The open-drop listing's binding.
fn drops_binding() -> String {
    digest16("inventory.drops")
}

/// One page of open drops after `cursor` (`d1-<lastId>-<binding>`).
pub(crate) fn drops<S: Storage>(
    storage: &mut S,
    cursor: Option<&str>,
    now: i64,
) -> Result<Response, Fault> {
    let binding = drops_binding();
    let after = match cursor {
        None => None,
        Some(c) => {
            let parsed = c
                .strip_prefix("d1-")
                .and_then(|rest| rest.split_once('-'))
                .filter(|(_, bound)| *bound == binding)
                .and_then(|(id, _)| DropId::parse(id).ok());
            match parsed {
                Some(id) => Some(id),
                None => return Ok(stale()),
            }
        }
    };
    let mut items = match storage.drops_page(after.as_ref(), PAGE + 1, now)? {
        Ok(items) => items,
        Err(r) => return Ok(Response::Refused(r)),
    };
    let next = if items.len() > PAGE as usize {
        items.truncate(PAGE as usize);
        items.last().map(|d| format!("d1-{}-{binding}", d.id))
    } else {
        None
    };
    Ok(Response::Drops { items, next })
}
