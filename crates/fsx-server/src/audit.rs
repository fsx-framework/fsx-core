// SPDX-License-Identifier: GPL-3.0-only
//! Committed-operation summaries for the adapter's log sinks (the `audit`
//! frame).
//!
//! An adapter that lists `audit` in its hello `accepts` gets one `audit`
//! frame after the result of each call whose method has a log category in
//! [`CATEGORIES`] and whose receipt is committed. A stored receipt answered
//! again for a retry is not audited twice. The frame names the category,
//! method, calling resource, actor kind (a session's character or the
//! resource itself) and the receipt's sequence, and summarizes the
//! committed result and the call's input: top-level scalars only, bounded,
//! with anything shaped like an external identifier or an IP address
//! redacted. It authorizes nothing and is best effort: a frame that does
//! not fit the outbound budget is dropped, never the link.

use fsx_core::outcome::{Receipt, Status};
use fsx_protocol::{Object, Value as Wire};
use fsx_types::MAX_WIRE_INT;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};

/// The log category of each audited method: the one table. A pattern
/// ending in `.*` covers every method under that prefix. A method this
/// build does not have is simply never seen, so methods of other modules
/// can be listed before they exist.
pub const CATEGORIES: &[(&str, &str)] = &[
    ("money.*", "money"),
    ("invoice.*", "money"),
    ("moderation.*", "moderation"),
    ("inventory.grant", "items"),
    ("inventory.take", "items"),
    ("vehicle.*", "vehicles"),
    // Staff group changes.
    ("groups.assignAny", "staff"),
    ("groups.removeAny", "staff"),
    ("groups.setPrimaryAny", "staff"),
    // Licence changes and character admin.
    ("licenses.issue", "staff"),
    ("licenses.suspend", "staff"),
    ("licenses.revoke", "staff"),
    ("character.rename", "staff"),
    ("character.forceDelete", "staff"),
    ("character.setSlots", "staff"),
    ("accounts.*", "money"),
    ("inventory.takeItem", "items"),
    ("inventory.setBagLimit", "items"),
    ("stash.*", "items"),
    ("inventory.grantTo", "items"),
    ("inventory.takeFrom", "items"),
];

/// Scalars kept per summarized object.
const MAX_ENTRIES: usize = 8;
/// Characters kept of a key and of a text value.
const MAX_KEY: usize = 32;
const MAX_TEXT: usize = 64;
/// Operations remembered so a retried receipt is not audited twice.
const REMEMBER: usize = 4096;
/// Identifier kinds FXServer reports (`license:...`); their values never
/// leave the core in a summary.
const IDENTIFIER_KINDS: &[&str] = &[
    "license", "license2", "steam", "discord", "fivem", "xbl", "live", "ip",
];
/// Key fragments whose values are redacted whatever they hold.
const SENSITIVE_KEYS: &[&str] = &[
    "identifier",
    "license",
    "token",
    "discord",
    "steam",
    "fivem",
    "endpoint",
    "address",
];
const REDACTED: &str = "redacted";

/// The log category of `method`, if it is audited.
pub fn category(method: &str) -> Option<&'static str> {
    CATEGORIES
        .iter()
        .find(|(pattern, _)| match pattern.strip_suffix('*') {
            Some(prefix) => method.len() > prefix.len() && method.starts_with(prefix),
            None => method == *pattern,
        })
        .map(|(_, c)| *c)
}

fn sensitive_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    SENSITIVE_KEYS.iter().any(|s| k.contains(s)) || ["ip", "xbl", "live"].contains(&k.as_str())
}

/// One word with an external identifier or IP address replaced.
fn redact_word(word: &str) -> String {
    if let Some((kind, rest)) = word.split_once(':')
        && !rest.is_empty()
        && IDENTIFIER_KINDS.contains(&kind.to_ascii_lowercase().as_str())
    {
        return format!("{}:{REDACTED}", kind.to_ascii_lowercase());
    }
    let bare = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != ':' && c != '.');
    let address = |w: &str| {
        w.parse::<std::net::IpAddr>().is_ok() || w.parse::<std::net::SocketAddr>().is_ok()
    };
    if address(word) || address(bare) {
        return REDACTED.to_owned();
    }
    word.to_owned()
}

/// Text with identifiers redacted, control characters spaced and the
/// length bounded on a character boundary.
pub fn redact_text(text: &str) -> String {
    let words: Vec<String> = text.split_whitespace().map(redact_word).collect();
    words
        .join(" ")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_TEXT)
        .collect()
}

fn bounded_key(key: &str) -> String {
    key.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '.')
        .take(MAX_KEY)
        .collect()
}

/// A scalar as the summary carries it: integers within the wire's range
/// stay numbers, other numbers become text, booleans stay, text is
/// redacted. Anything else is left out.
fn scalar(key: &str, v: &Value) -> Option<Value> {
    if sensitive_key(key) && !v.is_null() {
        return Some(REDACTED.into());
    }
    match v {
        Value::Bool(b) => Some((*b).into()),
        Value::Number(n) => match n.as_u64() {
            Some(u) if u <= u64::from(MAX_WIRE_INT) => Some(u.into()),
            _ => Some(redact_text(&n.to_string()).into()),
        },
        Value::String(s) => Some(redact_text(s).into()),
        _ => None,
    }
}

/// The bounded scalar summary of an object.
pub fn summarize(object: &Value) -> Value {
    let mut out = Map::new();
    if let Value::Object(map) = object {
        for (k, v) in map {
            if out.len() == MAX_ENTRIES {
                break;
            }
            let key = bounded_key(k);
            if key.is_empty() || out.contains_key(&key) {
                continue;
            }
            if let Some(s) = scalar(k, v) {
                out.insert(key, s);
            }
        }
    }
    Value::Object(out)
}

/// A call's wire input as a JSON object, for [`summarize`].
pub fn input_json(input: &Object) -> Value {
    let mut out = Map::new();
    for (k, v) in input.iter() {
        let value = match v {
            Wire::Bool(b) => (*b).into(),
            Wire::Int(n) => (*n).into(),
            Wire::Str(s) => s.clone().into(),
            // Only scalars are summarized.
            Wire::Null | Wire::Arr(_) | Wire::Obj(_) => continue,
        };
        out.insert(k.to_owned(), value);
    }
    Value::Object(out)
}

/// What the link remembers about an audited call until its result.
#[derive(Debug, Clone)]
pub struct Tag {
    pub category: &'static str,
    pub method: String,
    pub resource: String,
    /// The calling session; `None` for a resource-level call.
    pub session: Option<String>,
    /// The input's scalars, already summarized.
    pub input: Value,
}

impl Tag {
    /// A tag for `method`, or `None` when it has no log category.
    pub fn new(method: &str, resource: &str, session: Option<&str>, input: &Object) -> Option<Tag> {
        Some(Tag {
            category: category(method)?,
            method: method.to_owned(),
            resource: resource.to_owned(),
            session: session.map(str::to_owned),
            input: summarize(&input_json(input)),
        })
    }
}

/// One audit entry, as the `audit` frame carries it.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub category: &'static str,
    pub method: String,
    pub resource: String,
    pub session: Option<String>,
    pub sequence: u64,
    pub summary: Value,
}

impl Entry {
    /// The frame's fields after `v, kind, epoch, linkId`.
    pub fn fields(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("category".into(), self.category.into());
        m.insert("method".into(), self.method.clone().into());
        m.insert("resource".into(), self.resource.clone().into());
        match &self.session {
            Some(s) => {
                m.insert("actor".into(), "character".into());
                m.insert("sessionId".into(), s.clone().into());
            }
            None => {
                m.insert("actor".into(), "resource".into());
            }
        }
        m.insert("sequence".into(), self.sequence.to_string().into());
        m.insert("summary".into(), self.summary.clone());
        m
    }
}

/// One link's audit state: tags of calls in flight and the operations
/// already audited.
#[derive(Debug, Default)]
pub struct Log {
    tags: HashMap<u64, Tag>,
    recent: VecDeque<(String, u64)>,
    seen: HashSet<String>,
    /// The highest sequence forgotten from `recent`. Fresh commits arrive
    /// in sequence order, so a receipt at or below it is a replay.
    floor: u64,
}

impl Log {
    /// Remember an audited call by request ID until its result.
    pub fn note(&mut self, request: u64, tag: Tag) {
        self.tags.insert(request, tag);
    }

    /// The entry for request `request`'s result, once per operation: only
    /// a committed receipt that was not audited before. Forgets the tag.
    pub fn take(&mut self, request: u64, receipt: Option<&Receipt>) -> Option<Entry> {
        let tag = self.tags.remove(&request)?;
        let receipt = receipt.filter(|r| r.status == Status::Committed)?;
        let op = receipt.operation.as_str().to_owned();
        let sequence = receipt.sequence.get();
        if sequence <= self.floor || self.seen.contains(&op) {
            return None;
        }
        self.seen.insert(op.clone());
        self.recent.push_back((op, sequence));
        if self.recent.len() > REMEMBER
            && let Some((old, seq)) = self.recent.pop_front()
        {
            self.seen.remove(&old);
            self.floor = self.floor.max(seq);
        }
        let result = receipt.result.clone().unwrap_or_else(|| json!({}));
        Some(Entry {
            category: tag.category,
            method: tag.method,
            resource: tag.resource,
            session: tag.session,
            sequence,
            summary: json!({"result": summarize(&result), "input": tag.input}),
        })
    }
}
