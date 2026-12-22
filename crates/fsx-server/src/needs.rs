// SPDX-License-Identifier: GPL-3.0-only
//! The `status` module at the server boundary (`[status.<id>]`): needs such
//! as hunger and thirst. The `[status.<id>]` settings, the `status.adjust`
//! call, and the startup sync at `init`, `migrate --apply` and `serve`, which
//! also settles values a stopped core left decaying. (`status.rs` is the
//! offline status report.)

use crate::config::ConfigError;
use crate::log;
use fsx_core::executor::{At, Command, StatusCommand};
use fsx_core::outcome::Refusal;
use fsx_domain::inventory::Label;
use fsx_domain::status::{
    AdjustReason, AdjustStatus, MAX_STATUSES, StatusDefinition, StatusId, parse_delta,
};
use fsx_protocol::{Object, Value};
use fsx_storage::StorageError;
use fsx_storage::rusqlite::Connection;
use fsx_storage::status::catalog::{self, StatusPlan};
use fsx_types::{ErrorCode, OperationId, ResourceName};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;

/// `[status.<id>]`: one status definition.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawStatus {
    label: String,
    #[serde(default)]
    max: Option<i64>,
    #[serde(default)]
    start: Option<i64>,
    decay_per_hour: i64,
}

/// The effective status configuration.
#[derive(Clone, Debug, Serialize)]
pub struct StatusConfig {
    pub statuses: BTreeMap<String, StatusEntry>,
    /// The same definitions, validated, ordered by ID.
    #[serde(skip)]
    pub definitions: Vec<StatusDefinition>,
}

impl StatusConfig {
    /// Whether `id` is a configured status.
    pub fn has(&self, id: &str) -> bool {
        self.statuses.contains_key(id)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct StatusEntry {
    pub label: String,
    pub max: u32,
    pub start: u32,
    pub decay_per_hour: u32,
}

/// Default `max`, in points.
const DEFAULT_MAX: i64 = 100;

fn fail<T>(msg: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(msg.into()))
}

fn points(
    value: i64,
    low: i64,
    high: i64,
    rule: impl FnOnce() -> String,
) -> Result<u32, ConfigError> {
    if (low..=high).contains(&value) {
        u32::try_from(value).map_err(|_| ConfigError(rule()))
    } else {
        fail(rule())
    }
}

/// Validate `[status.<id>]` tables against the enabled modules: each needs
/// the status module; at most 16 (the projected field stays bounded).
pub(crate) fn config(
    raw: BTreeMap<String, RawStatus>,
    enabled: &[String],
) -> Result<Option<StatusConfig>, ConfigError> {
    if !enabled.iter().any(|m| m == "status") {
        if !raw.is_empty() {
            return fail("status definitions need module status, which is not enabled");
        }
        return Ok(None);
    }
    if raw.len() > MAX_STATUSES {
        return fail(format!("status: at most {MAX_STATUSES} statuses"));
    }
    let mut statuses = BTreeMap::new();
    let mut definitions = Vec::new();
    for (key, r) in raw {
        // An invalid key is not echoed: only the reason is reported.
        let id = StatusId::parse(&key).map_err(|e| ConfigError(format!("status: {e}")))?;
        let label =
            Label::parse(&r.label).map_err(|e| ConfigError(format!("status.{id}.label: {e}")))?;
        let max = points(r.max.unwrap_or(DEFAULT_MAX), 1, 1000, || {
            format!("status.{id}.max must be from 1 to 1000")
        })?;
        let start = points(r.start.unwrap_or(i64::from(max)), 0, i64::from(max), || {
            format!("status.{id}.start must be from 0 to max")
        })?;
        let decay = points(r.decay_per_hour, 0, i64::from(max), || {
            format!("status.{id}.decay_per_hour must be from 0 to max")
        })?;
        let def = StatusDefinition::new(id.clone(), label, max, start, decay)
            .map_err(|e| ConfigError(format!("status.{id}: {e}")))?;
        statuses.insert(
            key,
            StatusEntry {
                label: r.label,
                max,
                start,
                decay_per_hour: decay,
            },
        );
        definitions.push(def);
    }
    Ok(Some(StatusConfig {
        statuses,
        definitions,
    }))
}

fn invalid(message: &'static str) -> Refusal {
    Refusal::new(ErrorCode::InvalidArgument, message)
}

/// The executor command for `status.adjust`, its input validated:
/// `statusId` a catalog key, `delta` a nonzero canonical signed decimal
/// string of thousandths (the wire has no negative integers), `reason`
/// 1–48 of `a-z 0-9 . _ -`. The status's own range is checked against its
/// stored definition when it executes.
pub(crate) fn command(
    method: &str,
    at: At,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    if method != "status.adjust" {
        return Err(Refusal::new(ErrorCode::Unsupported, "unknown method"));
    }
    const FIELDS: [&str; 3] = ["statusId", "delta", "reason"];
    if input.keys().any(|k| !FIELDS.contains(&k)) {
        return Err(invalid("unknown input field"));
    }
    let status = match input.get("statusId") {
        Some(Value::Str(s)) => {
            StatusId::parse(s).map_err(|_| invalid("statusId is not a catalog key"))?
        }
        _ => return Err(invalid("statusId must be a string")),
    };
    let delta_milli = match input.get("delta") {
        Some(Value::Str(s)) => parse_delta(s).map_err(|_| {
            invalid("delta must be a nonzero signed decimal string of thousandths, at most 1000000")
        })?,
        _ => return Err(invalid("delta must be a signed decimal string")),
    };
    let reason = match input.get("reason") {
        Some(Value::Str(s)) => AdjustReason::parse(s)
            .map_err(|_| invalid("reason must be 1-48 characters of a-z 0-9 . _ -"))?,
        _ => return Err(invalid("reason must be a string")),
    };
    Ok(StatusCommand::Adjust {
        at,
        resource,
        operation: operation.ok_or_else(|| invalid("operationId is required"))?,
        input: AdjustStatus {
            status,
            delta_milli,
            reason,
        },
    }
    .into())
}

fn plan_json(p: &StatusPlan) -> serde_json::Value {
    json!({
        "defined": p.defined,
        "changed": p.changed,
        "restored": p.restored,
        "retired": p.retired,
        "valuesOpened": p.values_to_open,
        "clamped": p.clamped,
        "settled": p.settled,
    })
}

/// The configured definitions, or `None` with the module disabled.
fn definitions(cfg: &crate::config::Config) -> Option<&[StatusDefinition]> {
    cfg.status.as_ref().map(|s| s.definitions.as_slice())
}

/// Settle values a stopped core left decaying, then seed or confirm the
/// configured definitions. Runs whether or not the module is enabled: a
/// value never keeps decaying while its module is off. The caller holds
/// the world lock. The plan is reported when the module is enabled or a
/// value was settled.
pub(crate) fn sync(
    cfg: &crate::config::Config,
    conn: &mut Connection,
    now_ms: i64,
) -> Result<Option<serde_json::Value>, StorageError> {
    let plan = catalog::sync(conn, definitions(cfg), now_ms)?;
    if !plan.is_empty() {
        log::event("status.synced", plan_json(&plan));
    }
    Ok((cfg.status.is_some() || plan.settled > 0).then(|| plan_json(&plan)))
}

/// What a sync would do, without writing (`check`).
pub(crate) fn pending(
    cfg: &crate::config::Config,
    conn: &Connection,
) -> Result<Option<serde_json::Value>, StorageError> {
    let plan = catalog::plan(conn, definitions(cfg))?;
    Ok((cfg.status.is_some() || plan.settled > 0).then(|| plan_json(&plan)))
}
