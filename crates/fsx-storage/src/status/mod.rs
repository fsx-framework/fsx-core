// SPDX-License-Identifier: GPL-3.0-only
//! Status storage: per-character needs such as hunger and thirst, in
//! thousandths of a point.
//!
//! A value is stored with the millisecond it was stored at and whether its
//! character is selected; [`fsx_domain::status::current`] derives it at
//! any later moment. Nothing writes on a timer. Selecting a character
//! resumes decay (`select`); the end of a selection stores the derived
//! value and stops it (`release`); startup after a crash does the same for
//! whatever was left selected (`catalog::sync`). `status.adjust` and
//! `inventory.use` (`item_use.rs`) follow the receipt algorithm of
//! `identity.rs` and journal each value they change in `status_changes`.

pub mod catalog;
mod item_use;
pub mod reconcile;

pub(crate) use item_use::apply_use;

use crate::cached::Cached;
use crate::identity::{
    Entry, SqliteStorage, expect_one, find, integrity, outside_era, receipt, record,
};
use crate::tx::Transaction;
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::{Actor, Scope, StatusValue};
use fsx_domain::status::{
    ADJUST_VERSION, AdjustStatus, StatusId, StatusSpec, Stored, adjusted, current,
};
use fsx_types::{CharacterId, EraId, ErrorCode};
use rusqlite::{Connection, OptionalExtension, params};

fn corrupt(what: &str) -> Fault {
    Fault::Integrity(format!("stored status has an invalid {what}"))
}

pub(crate) fn disabled() -> Refusal {
    Refusal::new(ErrorCode::Unsupported, "status is not enabled")
}

/// One stored value of a character with its definition.
#[derive(Clone, Debug)]
pub(crate) struct Value {
    pub(crate) status: StatusId,
    pub(crate) version: i64,
    pub(crate) spec: StatusSpec,
    pub(crate) stored: Stored,
}

impl Value {
    /// The value derived at `now_ms`.
    pub(crate) fn at(&self, now_ms: i64) -> i64 {
        current(self.spec, self.stored, now_ms)
    }
}

fn spec_of(max: i64, decay: i64) -> Result<StatusSpec, Fault> {
    let max = u32::try_from(max).map_err(|_| corrupt("maximum"))?;
    let decay = u32::try_from(decay).map_err(|_| corrupt("decay"))?;
    StatusSpec::new(max, decay).map_err(|_| corrupt("definition"))
}

fn value_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(String, i64, i64, i64, i64, i64, i64)> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
    ))
}

fn to_value(row: (String, i64, i64, i64, i64, i64, i64)) -> Result<Value, Fault> {
    let (id, version, max, decay, value, as_of, selected) = row;
    Ok(Value {
        status: StatusId::parse(&id).map_err(|_| corrupt("status ID"))?,
        version,
        spec: spec_of(max, decay)?,
        stored: Stored {
            value_milli: value,
            as_of_ms: as_of,
            selected: match selected {
                0 => false,
                1 => true,
                _ => return Err(corrupt("selection flag")),
            },
        },
    })
}

const VALUE_COLUMNS: &str = "d.status_id, d.version, d.max_points, d.decay_per_hour, \
     v.value_milli, v.as_of_ms, v.selected \
     FROM character_status v JOIN status_definitions d ON d.status_id = v.status_id";

/// The character's value of an active (configured) status. `None` when the
/// status is unknown or retired; a configured status without a value for
/// the character is an integrity fault.
pub(crate) fn load_active(
    conn: &Connection,
    character: &CharacterId,
    status: &StatusId,
) -> Result<Option<Value>, Fault> {
    let active: bool = conn
        .query_row_cached(
            "SELECT EXISTS (SELECT 1 FROM status_definitions \
             WHERE status_id = ?1 AND retired_at IS NULL)",
            [status.as_str()],
            |r| r.get(0),
        )
        .map_err(integrity)?;
    if !active {
        return Ok(None);
    }
    let row = conn
        .query_row_cached(
            &format!("SELECT {VALUE_COLUMNS} WHERE v.character_id = ?1 AND v.status_id = ?2"),
            params![character.as_str(), status.as_str()],
            value_row,
        )
        .optional()
        .map_err(integrity)?;
    match row {
        Some(row) => Ok(Some(to_value(row)?)),
        None => Err(Fault::Integrity(
            "a character has no value for a configured status".into(),
        )),
    }
}

/// Store `value` at `as_of_ms` with `selected`, guarded by the row read.
pub(crate) fn store(
    tx: &Transaction<'_>,
    character: &CharacterId,
    old: &Value,
    value_milli: i64,
    as_of_ms: i64,
    selected: bool,
) -> Result<(), Fault> {
    expect_one(tx.execute_cached(
        "UPDATE character_status SET value_milli = ?1, as_of_ms = ?2, selected = ?3 \
         WHERE character_id = ?4 AND status_id = ?5 \
         AND value_milli = ?6 AND as_of_ms = ?7 AND selected = ?8",
        params![
            value_milli,
            as_of_ms,
            i64::from(selected),
            character.as_str(),
            old.status.as_str(),
            old.stored.value_milli,
            old.stored.as_of_ms,
            i64::from(old.stored.selected)
        ],
    ))
}

/// One journaled change of one operation.
pub(crate) struct Change<'a> {
    pub(crate) key_id: i64,
    pub(crate) character: &'a CharacterId,
    pub(crate) value: &'a Value,
    pub(crate) delta_milli: i64,
    pub(crate) before: i64,
    pub(crate) after: i64,
    pub(crate) reason: &'a str,
    pub(crate) at_ms: i64,
}

pub(crate) fn journal(tx: &Transaction<'_>, c: &Change<'_>) -> Result<(), Fault> {
    expect_one(tx.execute_cached(
        "INSERT INTO status_changes (key_id, character_id, status_id, definition_version, \
         delta_milli, before_milli, after_milli, reason, at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            c.key_id,
            c.character.as_str(),
            c.value.status.as_str(),
            c.value.version,
            c.delta_milli,
            c.before,
            c.after,
            c.reason,
            c.at_ms
        ],
    ))
}

/// Give a new character each configured status at its start value, not
/// selected. Runs inside the `character.create` transaction.
pub(crate) fn open_values(
    tx: &Transaction<'_>,
    character: &CharacterId,
    now: i64,
) -> Result<(), Fault> {
    let at_ms = now.checked_mul(1000).filter(|t| *t >= 0).unwrap_or(0);
    tx.execute_cached(
        "INSERT INTO character_status (character_id, status_id, value_milli, as_of_ms, selected) \
         SELECT ?1, status_id, start_points * 1000, ?2, 0 FROM status_definitions \
         WHERE retired_at IS NULL",
        params![character.as_str(), at_ms],
    )
    .map(drop)
    .map_err(integrity)
}

/// Every active status of a character for its projected view, by ID.
pub(crate) fn values(
    s: &mut SqliteStorage,
    character: &CharacterId,
) -> Result<Result<Vec<StatusValue>, Refusal>, Fault> {
    if !s.modules().status {
        return Ok(Err(disabled()));
    }
    let conn = s.connection();
    // Cached: every refresh of `status` runs it.
    let missing: i64 = conn
        .prepare_cached(
            "SELECT count(*) FROM status_definitions d WHERE d.retired_at IS NULL AND NOT EXISTS \
             (SELECT 1 FROM character_status v WHERE v.status_id = d.status_id \
              AND v.character_id = ?1)",
        )
        .and_then(|mut st| st.query_row([character.as_str()], |r| r.get(0)))
        .map_err(integrity)?;
    if missing != 0 {
        return Err(Fault::Integrity(
            "a selected character has no value for a configured status".into(),
        ));
    }
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {VALUE_COLUMNS} WHERE v.character_id = ?1 AND d.retired_at IS NULL \
             ORDER BY d.status_id"
        ))
        .map_err(integrity)?;
    let rows = stmt
        .query_map([character.as_str()], value_row)
        .map_err(integrity)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(integrity)?;
    rows.into_iter()
        .map(|row| {
            let v = to_value(row)?;
            Ok(StatusValue {
                id: v.status,
                value_milli: v.stored.value_milli,
                max_milli: v.spec.max_milli(),
                decay_milli_per_hour: v.spec.decay_milli(),
                as_of_ms: v.stored.as_of_ms,
                active: v.stored.selected,
            })
        })
        .collect::<Result<Vec<_>, Fault>>()
        .map(Ok)
}

/// The character's values with `selected` as given, any status.
fn rows_where_selected(
    conn: &Connection,
    character: &CharacterId,
    selected: bool,
    active_only: bool,
) -> Result<Vec<Value>, Fault> {
    let retired = if active_only {
        " AND d.retired_at IS NULL"
    } else {
        ""
    };
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {VALUE_COLUMNS} WHERE v.character_id = ?1 AND v.selected = ?2{retired} \
             ORDER BY d.status_id"
        ))
        .map_err(integrity)?;
    let rows = stmt
        .query_map(params![character.as_str(), i64::from(selected)], value_row)
        .map_err(integrity)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(integrity)?;
    rows.into_iter().map(to_value).collect()
}

/// A bookkeeping transaction outside any receipt: busy is a storage fault.
fn begin(s: &mut SqliteStorage) -> Result<Transaction<'_>, Fault> {
    match s.begin()? {
        Ok(tx) => Ok(tx),
        Err(_) => Err(Fault::Storage {
            condition: "busy",
            detail: "status bookkeeping could not begin".into(),
        }),
    }
}

/// Resume decay for a character being selected: each configured status
/// not yet selected continues from its stored value at `now_ms`.
pub(crate) fn select(
    s: &mut SqliteStorage,
    character: &CharacterId,
    now_ms: i64,
) -> Result<(), Fault> {
    if !s.modules().status {
        return Ok(());
    }
    if rows_where_selected(s.connection(), character, false, true)?.is_empty() {
        return Ok(());
    }
    let tx = begin(s)?;
    for v in rows_where_selected(&tx, character, false, true)? {
        let at = now_ms.max(0);
        store(&tx, character, &v, v.at(at), at, true)?;
    }
    crate::identity::commit(tx)
}

/// Stop decay for a character whose selection ended: store each selected
/// value as derived at `now_ms`. Runs whether or not the module is enabled,
/// so a value never keeps decaying after a configuration change.
pub(crate) fn release(
    s: &mut SqliteStorage,
    character: &CharacterId,
    now_ms: i64,
) -> Result<(), Fault> {
    if rows_where_selected(s.connection(), character, true, false)?.is_empty() {
        return Ok(());
    }
    let tx = begin(s)?;
    for v in rows_where_selected(&tx, character, true, false)? {
        let at = now_ms.max(0);
        store(&tx, character, &v, v.at(at), at, false)?;
    }
    crate::identity::commit(tx)
}

fn adjust_entry<'a>(intent: &'a str, character: &'a CharacterId, result: &'a str) -> Entry<'a> {
    Entry {
        command: "status.adjust",
        version: ADJUST_VERSION,
        intent: Some(intent),
        status: Status::Committed,
        reason: None,
        result: Some(result),
        subject: Some(character.as_str()),
    }
}

/// Durable `status.adjust`: the value derived now, changed by the delta and
/// clamped, stored with the receipt, its audit event and one journaled
/// change.
pub(crate) fn adjust(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &AdjustStatus,
    now_ms: i64,
) -> Result<Answer, Fault> {
    if !s.modules().status {
        return Ok(Err(disabled()));
    }
    let now = now_ms.div_euclid(1000);
    let intent = input.intent();
    let low = s.low_space();
    let tx = match s.begin()? {
        Ok(tx) => tx,
        Err(r) => return Ok(Err(r)),
    };
    // Receipt first: a cancelled key stays cancelled; an identical tuple
    // returns the stored outcome; a different tuple is a conflict.
    if let Some(row) = find(&tx, scope)? {
        if row.status == "cancelled" || row.intent.as_deref() == Some(intent.as_str()) {
            return Ok(Ok(receipt(&scope.operation, &row)?));
        }
        return Ok(Err(Refusal::new(
            ErrorCode::IdConflict,
            "operation ID reused with different input",
        )));
    }
    if scope.operation.era() != *era {
        return Ok(Err(outside_era()));
    }
    if let Some(r) = low {
        return Ok(Err(r));
    }
    let Actor::Character(character) = &scope.actor else {
        return Err(Fault::Integrity(
            "status.adjust without a character actor".into(),
        ));
    };
    let Some(value) = load_active(&tx, character, &input.status)? else {
        return Ok(Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "statusId is not a configured status",
        )));
    };
    if !input.fits(value.spec) {
        return Ok(Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "delta exceeds the status's full range",
        )));
    }
    let at = now_ms.max(0);
    let before = value.at(at);
    let after = adjusted(value.spec, before, input.delta_milli);
    store(&tx, character, &value, after, at, value.stored.selected)?;
    let result = serde_json::json!({
        "statusId": input.status.as_str(),
        "value": after,
        "asOf": at.to_string(),
    })
    .to_string();
    let row = record(
        &tx,
        scope,
        era,
        &adjust_entry(&intent, character, &result),
        now,
    )?;
    journal(
        &tx,
        &Change {
            key_id: row.key_id,
            character,
            value: &value,
            delta_milli: input.delta_milli,
            before,
            after,
            reason: input.reason.as_str(),
            at_ms: at,
        },
    )?;
    crate::identity::commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}
