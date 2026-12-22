// SPDX-License-Identifier: GPL-3.0-only
//! `operation.recent` paging on the executor: an actor's receipts for one
//! resource, newest first, with cursors bound to their owner and query.

use crate::executor::Response;
use crate::outcome::{Fault, Refusal};
use crate::storage::{Actor, Storage};
use fsx_types::{ErrorCode, ResourceName};

/// Receipts per `operation.recent` page.
pub const PAGE: u32 = 16;

/// One page of `actor`'s receipts for `resource` after `cursor`.
pub(crate) fn page<S: Storage>(
    storage: &mut S,
    actor: &Actor,
    resource: &ResourceName,
    cursor: Option<&str>,
) -> Result<Response, Fault> {
    let binding = cursor_binding(actor, resource);
    let before = match cursor.map(|c| parse_cursor(c, &binding)) {
        None => None,
        Some(Some(seq)) => Some(seq),
        Some(None) => {
            return Ok(Response::Refused(Refusal::new(
                ErrorCode::StaleCursor,
                "cursor does not belong to this query",
            )));
        }
    };
    let mut items = storage.recent(actor, resource, before, PAGE + 1)?;
    let next = if items.len() > PAGE as usize {
        items.truncate(PAGE as usize);
        items
            .last()
            .map(|r| format!("v1-{}-{binding}", r.sequence.get()))
    } else {
        None
    };
    Ok(Response::Page { items, next })
}

/// Binds a cursor to its owner and query, so a cursor from one actor or
/// resource cannot page another's history. A non-secret digest is enough:
/// cursors grant nothing, and every query is scoped by the session's own
/// actor and the verified resource anyway.
fn cursor_binding(actor: &Actor, resource: &ResourceName) -> String {
    digest16(&format!(
        "operation.recent\u{0}{}\u{0}{}\u{0}{}",
        actor.kind(),
        actor.id(),
        resource.as_str()
    ))
}

/// A non-secret 16-hex-digit digest of `text` for cursor bindings: two
/// FNV-1a passes with different seeds.
pub(crate) fn digest16(text: &str) -> String {
    let mut out = String::with_capacity(16);
    for seed in [0xcbf2_9ce4_8422_2325u64, 0x8422_2325_cbf2_9ce4u64] {
        let mut h = seed;
        for b in text.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        out.push_str(&format!("{:08x}", h >> 32));
    }
    out
}

/// `v1-<sequence>-<binding>` for this query, or None.
fn parse_cursor(cursor: &str, binding: &str) -> Option<u64> {
    let rest = cursor.strip_prefix("v1-")?;
    let (seq, bound) = rest.split_once('-')?;
    if bound != binding
        || seq.is_empty()
        || seq.len() > 19
        || !seq.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    seq.parse().ok().filter(|n: &u64| *n > 0)
}
