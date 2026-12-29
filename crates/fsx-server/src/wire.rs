// SPDX-License-Identifier: GPL-3.0-only
//! Wire 1.0 frames for the adapter link. Inbound frames are parsed strictly
//! into typed values; anything malformed is a protocol violation that closes
//! the link, while a well-framed call with bad method input gets a typed
//! error result.

use fsx_core::outcome::Refusal;
use fsx_core::projection::{Requires, Update};
use fsx_protocol::{FieldError, Object, Value, field, only, optional};
use fsx_types::{
    ConnectionNonce, ErrorCode, FinalSource, Generation, InstanceId, OperationId, RequestId,
    ResourceName, SessionId, ViewRev, WorldId,
};
use serde_json::{Map, json};

pub const VERSION: &str = "1.0";
/// Most milliseconds a caller may ask for; the core clamps further.
pub const MAX_BUDGET_MS: u32 = 120_000;

/// A frame the core refuses to process: the link closes.
#[derive(Debug, PartialEq, Eq)]
pub struct Violation(pub String);

impl From<FieldError> for Violation {
    fn from(e: FieldError) -> Self {
        Violation(e.to_string())
    }
}

type R<T> = Result<T, Violation>;

fn bad<T>(msg: &str) -> R<T> {
    Err(Violation(msg.to_owned()))
}

fn strings(obj: &Object, name: &'static str, max: usize) -> R<Vec<String>> {
    let Some(Value::Arr(items)) = obj.get(name) else {
        return bad(&format!("field {name} must be an array"));
    };
    if items.len() > max {
        return bad(&format!("field {name} has too many entries"));
    }
    items
        .iter()
        .map(|v| match v {
            Value::Str(s) if !s.is_empty() && s.len() <= 64 => Ok(s.clone()),
            _ => bad(&format!("field {name} must hold short strings")),
        })
        .collect()
}

fn kind(obj: &Object) -> R<String> {
    Ok(field::<String>(obj, "kind")?)
}

#[derive(Debug)]
pub struct Hello {
    pub world: WorldId,
    pub versions: Vec<String>,
    pub required: Vec<String>,
    pub max_frame: u32,
    /// Optional additions the adapter asked for: `adapter` settings in the
    /// welcome, `audit` frames.
    pub accepts: Vec<String>,
}

/// What an adapter may ask for in `hello` `accepts`: the welcome's
/// `adapter` settings object, `audit` frames and `money.changed` events in
/// `money` frames (`moneyChanges`). The core sends none of them to an adapter
/// that does not ask.
pub const ACCEPTS: &[&str] = &["adapter", "audit", "moneyChanges"];

/// The first frame after TLS. It carries no link identity yet.
pub fn parse_hello(obj: &Object) -> R<Hello> {
    if kind(obj)? != "hello" {
        return bad("the first frame must be hello");
    }
    only(
        obj,
        &[
            "kind", "world", "versions", "required", "maxFrame", "accepts",
        ],
    )?;
    let accepts = match obj.get("accepts") {
        None => Vec::new(),
        Some(_) => strings(obj, "accepts", ACCEPTS.len())?,
    };
    for (i, a) in accepts.iter().enumerate() {
        if !ACCEPTS.contains(&a.as_str()) || accepts[..i].contains(a) {
            return bad("accepts must list optional additions once each");
        }
    }
    // A small limit is a negotiation failure (refused INCOMPATIBLE), not a
    // malformed frame, so any positive integer parses.
    let max_frame = match obj.get("maxFrame") {
        Some(Value::Int(n)) if *n >= 1 => *n,
        _ => return bad("maxFrame must be a positive integer"),
    };
    Ok(Hello {
        world: field(obj, "world")?,
        versions: strings(obj, "versions", 8)?,
        required: strings(obj, "required", 16)?,
        max_frame,
        accepts,
    })
}

/// A request's correlation and budget.
#[derive(Debug, Clone)]
pub struct Req {
    pub id: RequestId,
    pub budget_ms: u32,
}

#[derive(Debug)]
pub enum Inbound {
    Ping {
        nonce: String,
    },
    /// Liveness only; its nonce is checked for shape and discarded.
    Pong,
    Register {
        req: Req,
        resource: ResourceName,
        instance: InstanceId,
        required: Vec<String>,
    },
    Retire {
        req: Req,
        resource: ResourceName,
        instance: InstanceId,
    },
    Bind {
        req: Req,
        source: FinalSource,
        nonce: ConnectionNonce,
        provider: String,
        identifier: String,
        /// The connection's hardware token digests, at most 16.
        tokens: Vec<fsx_domain::admin::TokenHash>,
    },
    Close {
        req: Req,
        nonce: ConnectionNonce,
    },
    /// The adapter lost a view's stream order (`repair`). The adapter's last
    /// revision is checked for shape only: the answer is a full snapshot
    /// either way.
    Repair {
        req: Req,
        session: SessionId,
        generation: Generation,
        sync: String,
    },
    /// The adapter installed a snapshot (`installed`).
    Installed {
        req: Req,
        session: SessionId,
        generation: Generation,
        sync: String,
        rev: ViewRev,
    },
    Call {
        req: Req,
        resource: ResourceName,
        instance: InstanceId,
        /// The actor's session and generation; absent together on a
        /// resource-level read (`methods::RESOURCE_METHODS`).
        session: Option<(SessionId, Generation)>,
        method: String,
        input: Object,
        operation: Option<OperationId>,
    },
    /// A change the adapter already answered.
    Decided {
        req: Req,
        call: crate::link::decided::Decided,
    },
}

fn request(obj: &Object) -> R<Req> {
    let budget_ms = match obj.get("budgetMs") {
        Some(Value::Int(n)) if (1..=MAX_BUDGET_MS).contains(n) => *n,
        _ => return bad("budgetMs must be an integer from 1 to 120000"),
    };
    Ok(Req {
        id: field(obj, "requestId")?,
        budget_ms,
    })
}

fn nonce_text(obj: &Object) -> R<String> {
    match obj.get("nonce") {
        Some(Value::Str(s)) if !s.is_empty() && s.len() <= 64 => Ok(s.clone()),
        _ => bad("nonce must be a short string"),
    }
}

fn sync_id(obj: &Object) -> R<String> {
    let sync: String = field(obj, "syncId")?;
    if sync.is_empty() || sync.len() > 64 {
        return bad("syncId must be a short string");
    }
    Ok(sync)
}

/// Parse a frame on an established link. `epoch` and `link` must match.
pub fn parse_link(obj: &Object, epoch: &str, link: &str) -> R<Inbound> {
    if field::<String>(obj, "v")? != VERSION {
        return bad("unsupported frame version");
    }
    if field::<String>(obj, "epoch")? != epoch || field::<String>(obj, "linkId")? != link {
        return bad("frame for another link");
    }
    const BASE: [&str; 4] = ["v", "kind", "epoch", "linkId"];
    let with = |extra: &[&'static str]| -> Vec<&'static str> {
        BASE.iter().chain(extra).copied().collect()
    };
    Ok(match kind(obj)?.as_str() {
        "ping" => {
            only(obj, &with(&["nonce"]))?;
            Inbound::Ping {
                nonce: nonce_text(obj)?,
            }
        }
        "pong" => {
            only(obj, &with(&["nonce"]))?;
            nonce_text(obj)?;
            Inbound::Pong
        }
        "register" => {
            only(
                obj,
                &with(&[
                    "requestId",
                    "budgetMs",
                    "resource",
                    "instance",
                    "required",
                    "sdkVersion",
                ]),
            )?;
            let _sdk: String = field(obj, "sdkVersion")?;
            Inbound::Register {
                req: request(obj)?,
                resource: field(obj, "resource")?,
                instance: field(obj, "instance")?,
                required: strings(obj, "required", 16)?,
            }
        }
        "retire" => {
            only(
                obj,
                &with(&["requestId", "budgetMs", "resource", "instance"]),
            )?;
            Inbound::Retire {
                req: request(obj)?,
                resource: field(obj, "resource")?,
                instance: field(obj, "instance")?,
            }
        }
        "bind" => {
            only(
                obj,
                &with(&[
                    "requestId",
                    "budgetMs",
                    "source",
                    "nonce",
                    "provider",
                    "identifier",
                    "tokens",
                ]),
            )?;
            let Ok(tokens) = crate::identity_admin::tokens(obj.get("tokens")) else {
                return bad("tokens must be at most 16 SHA-256 digests");
            };
            Inbound::Bind {
                req: request(obj)?,
                source: field(obj, "source")?,
                nonce: field(obj, "nonce")?,
                provider: field(obj, "provider")?,
                identifier: field(obj, "identifier")?,
                tokens,
            }
        }
        "close" => {
            only(
                obj,
                &with(&["requestId", "budgetMs", "nonce", "reason", "sessionId"]),
            )?;
            let _reason: String = field(obj, "reason")?;
            let _session: Option<SessionId> = optional(obj, "sessionId")?;
            Inbound::Close {
                req: request(obj)?,
                nonce: field(obj, "nonce")?,
            }
        }
        "repair" => {
            only(
                obj,
                &with(&[
                    "requestId",
                    "budgetMs",
                    "sessionId",
                    "generation",
                    "lastRev",
                    "syncId",
                ]),
            )?;
            let _last: ViewRev = field(obj, "lastRev")?;
            Inbound::Repair {
                req: request(obj)?,
                session: field(obj, "sessionId")?,
                generation: field(obj, "generation")?,
                sync: sync_id(obj)?,
            }
        }
        "installed" => {
            only(
                obj,
                &with(&[
                    "requestId",
                    "budgetMs",
                    "sessionId",
                    "generation",
                    "syncId",
                    "rev",
                ]),
            )?;
            Inbound::Installed {
                req: request(obj)?,
                session: field(obj, "sessionId")?,
                generation: field(obj, "generation")?,
                sync: sync_id(obj)?,
                rev: field(obj, "rev")?,
            }
        }
        "call" => {
            only(
                obj,
                &with(&[
                    "requestId",
                    "budgetMs",
                    "resource",
                    "instance",
                    "sessionId",
                    "generation",
                    "method",
                    "input",
                    "operationId",
                ]),
            )?;
            let input = match obj.get("input") {
                Some(Value::Obj(o)) => o.clone(),
                _ => return bad("input must be an object"),
            };
            let session: Option<SessionId> = optional(obj, "sessionId")?;
            let generation: Option<Generation> = optional(obj, "generation")?;
            let session = match (session, generation) {
                (Some(s), Some(g)) => Some((s, g)),
                (None, None) => None,
                _ => return bad("sessionId and generation come together"),
            };
            Inbound::Call {
                req: request(obj)?,
                resource: field(obj, "resource")?,
                instance: field(obj, "instance")?,
                session,
                method: field(obj, "method")?,
                input,
                operation: optional(obj, "operationId")?,
            }
        }
        "decided" => {
            only(
                obj,
                &with(&[
                    "requestId",
                    "budgetMs",
                    "resource",
                    "characterId",
                    "method",
                    "input",
                    "operationId",
                    "sessionId",
                ]),
            )?;
            let input = match obj.get("input") {
                Some(Value::Obj(o)) => o.clone(),
                _ => return bad("input must be an object"),
            };
            Inbound::Decided {
                req: request(obj)?,
                call: crate::link::decided::Decided {
                    resource: field(obj, "resource")?,
                    character: optional(obj, "characterId")?,
                    method: field(obj, "method")?,
                    input,
                    operation: optional(obj, "operationId")?,
                    session: optional(obj, "sessionId")?,
                },
            }
        }
        _ => return bad("unknown frame kind"),
    })
}

/// Outbound frame builder bound to one link.
#[derive(Debug, Clone)]
pub struct Out {
    pub epoch: String,
    pub link: String,
}

fn bounded(message: &str) -> &str {
    let mut end = message.len().min(200);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    &message[..end]
}

impl Out {
    fn base(&self, kind: &str) -> Map<String, serde_json::Value> {
        let mut m = Map::new();
        m.insert("v".into(), VERSION.into());
        m.insert("kind".into(), kind.into());
        m.insert("epoch".into(), self.epoch.clone().into());
        m.insert("linkId".into(), self.link.clone().into());
        m
    }

    pub fn ping(&self, nonce: &str) -> serde_json::Value {
        let mut m = self.base("ping");
        m.insert("nonce".into(), nonce.into());
        m.into()
    }

    pub fn pong(&self, nonce: &str) -> serde_json::Value {
        let mut m = self.base("pong");
        m.insert("nonce".into(), nonce.into());
        m.into()
    }

    pub fn draining(&self, remaining_ms: u64, reason: &str) -> serde_json::Value {
        let mut m = self.base("draining");
        m.insert("remainingMs".into(), remaining_ms.into());
        m.insert("reason".into(), reason.into());
        m.into()
    }

    /// A full view at `rev`: revision 1 for a loading generation, the
    /// current revision for a repair (`snapshot`).
    pub fn snapshot(
        &self,
        session: &SessionId,
        generation: Generation,
        sync: &str,
        rev: u64,
        view: &serde_json::Value,
    ) -> serde_json::Value {
        let mut m = self.base("snapshot");
        m.insert("sessionId".into(), session.as_str().into());
        m.insert("generation".into(), generation.get().into());
        m.insert("syncId".into(), sync.into());
        m.insert("rev".into(), rev.to_string().into());
        m.insert("view".into(), view.clone());
        m.into()
    }

    /// One atomic batch of view updates in executor order.
    pub fn changes(&self, updates: &[Update]) -> serde_json::Value {
        let mut m = self.base("changes");
        let updates: Vec<serde_json::Value> = updates.iter().map(Update::to_json).collect();
        m.insert("updates".into(), updates.into());
        m.into()
    }

    /// Changed stashes and drops in executor order (`inventory.container`,
    /// in order), ahead of the result of the job that changed them.
    pub fn containers(&self, events: &[fsx_core::containers::ContainerEvent]) -> serde_json::Value {
        let mut m = self.base("containers");
        let list: Vec<serde_json::Value> = events.iter().map(|e| e.to_json()).collect();
        m.insert("containers".into(), list.into());
        m.into()
    }

    /// Changed character data keys (`character.data`), ahead of the result of
    /// the `data.set` that changed them.
    pub fn data(&self, events: &[fsx_core::identity::DataEvent]) -> serde_json::Value {
        let mut m = self.base("data");
        let list: Vec<serde_json::Value> = events.iter().map(|e| e.to_json()).collect();
        m.insert("events".into(), list.into());
        m.into()
    }

    /// A committed operation's summary for the log sinks, after its
    /// result (`crate::audit`).
    pub fn audit(&self, entry: &crate::audit::Entry) -> serde_json::Value {
        let mut m = self.base("audit");
        m.extend(entry.fields());
        m.into()
    }

    /// Changed vehicles in executor order (`vehicle.changed`), ahead of the
    /// result of the job that changed them.
    pub fn vehicles(&self, events: &[fsx_core::vehicles::VehicleEvent]) -> serde_json::Value {
        let mut m = self.base("vehicles");
        let list: Vec<serde_json::Value> = events.iter().map(|e| e.to_json()).collect();
        m.insert("vehicles".into(), list.into());
        m.into()
    }

    /// An `identity` frame: `license.changed`, `character.created` and
    /// `character.deleted` events in executor order, ahead of the result of
    /// the call that raised them.
    pub fn identity(&self, events: &[fsx_core::admin::IdentityEvent]) -> serde_json::Value {
        let mut m = self.base("identity");
        let list: Vec<serde_json::Value> = events.iter().map(|e| e.to_json()).collect();
        m.insert("events".into(), list.into());
        m.into()
    }

    /// A `money` frame: `money.payroll` and `invoice.changed` events in
    /// executor order.
    pub fn money(&self, events: &[fsx_core::money::MoneyEvent]) -> serde_json::Value {
        let mut m = self.base("money");
        let list: Vec<serde_json::Value> = events.iter().map(|e| e.to_json()).collect();
        m.insert("events".into(), list.into());
        m.into()
    }

    pub fn value(&self, id: &RequestId, value: serde_json::Value) -> serde_json::Value {
        self.value_requiring(id, value, None)
    }

    /// A success that the caller may deliver only once `requires` is
    /// installed for its view (`result`).
    pub fn value_requiring(
        &self,
        id: &RequestId,
        value: serde_json::Value,
        requires: Option<&Requires>,
    ) -> serde_json::Value {
        let mut m = self.base("result");
        m.insert("requestId".into(), id.to_string().into());
        if let Some(r) = requires {
            m.insert(
                "requires".into(),
                json!({"sessionId": r.session.as_str(), "generation": r.generation.get(),
                       "rev": r.rev.to_string()}),
            );
        }
        m.insert("value".into(), value);
        m.into()
    }

    pub fn error(&self, id: &RequestId, refusal: &Refusal) -> serde_json::Value {
        let mut m = self.base("result");
        m.insert("requestId".into(), id.to_string().into());
        let mut err = error_json(refusal.code, refusal.message);
        if let Some(ms) = refusal.retry_after_ms {
            err["retryAfterMs"] = ms.into();
        }
        m.insert("error".into(), err);
        m.into()
    }
}

pub fn error_json(code: ErrorCode, message: &str) -> serde_json::Value {
    json!({"code": code.as_str(), "message": bounded(message), "retry": code.retry().as_str()})
}

/// Handshake refusal: sent before closing, with no session data.
pub fn refused(code: ErrorCode, message: &str) -> serde_json::Value {
    let mut v = error_json(code, message);
    v["kind"] = "refused".into();
    v
}
