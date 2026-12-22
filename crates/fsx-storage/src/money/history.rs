// SPDX-License-Identifier: GPL-3.0-only
//! `money.history`: a character's ledger entries, newest first, by durable
//! sequence and posting line. The counterparty is only the kind of the other
//! side of the transaction, never its identity.

use super::{invalid, settings};
use crate::identity::{SqliteStorage, integrity};
use fsx_core::money::HistoryEntry;
use fsx_core::outcome::{Fault, Refusal};
use fsx_domain::money::{AccountKind, Counterparty};
use fsx_types::CharacterId;
use rusqlite::params;

/// The counterparty of a stored owner kind (`self` for another kind of
/// the same character).
fn counterparty(stored: &str) -> Option<Counterparty> {
    Some(match stored {
        "self" => Counterparty::Own,
        "character" => Counterparty::Character,
        "group" => Counterparty::Group,
        "merchant" => Counterparty::Merchant,
        "clearing" => Counterparty::Issuance,
        "sink" => Counterparty::Sink,
        "account" => Counterparty::Account,
        _ => return None,
    })
}

/// Up to `limit` entries of `character`, in `kind` only if given, before
/// `(sequence, line)` when given.
pub(crate) fn page(
    s: &SqliteStorage,
    character: &CharacterId,
    kind: Option<&AccountKind>,
    before: Option<(u64, u32)>,
    limit: u32,
) -> Result<Result<Vec<HistoryEntry>, Refusal>, Fault> {
    let settings = match settings(s) {
        Ok(v) => v,
        Err(r) => return Ok(Err(r)),
    };
    if let Some(k) = kind
        && settings.money.kinds.get(k).is_none()
    {
        return Ok(Err(invalid("kind is not a configured account kind")));
    }
    entries(
        s.connection(),
        CHARACTER,
        character.as_str(),
        settings.currency,
        kind,
        before,
        limit,
    )
    .map(Ok)
}

/// A character's wallets, of one kind when `?3` is given.
const CHARACTER: &str = "w.owner_kind = 'character' AND w.character_id = ?1";
/// A joint account's wallet.
pub(crate) const ACCOUNT: &str = "w.owner_kind = 'account' AND w.account_id = ?1";

/// Up to `limit` entries of the wallets `holder` selects (`?1` is `id`),
/// in `kind` only if given, before `(sequence, line)` when given.
pub(crate) fn entries(
    conn: &rusqlite::Connection,
    holder: &str,
    id: &str,
    currency: fsx_domain::economy::Currency,
    kind: Option<&AccountKind>,
    before: Option<(u64, u32)>,
    limit: u32,
) -> Result<Vec<HistoryEntry>, Fault> {
    let (seq, line) = match before {
        Some((s, l)) => (Some(i64::try_from(s).unwrap_or(i64::MAX)), i64::from(l)),
        None => (None, 0),
    };
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT t.ledger_id, t.sequence, e.line, w.kind, e.amount, t.reason, t.created_at, \
             (SELECT CASE WHEN w2.owner_kind = 'character' AND w2.character_id = w.character_id \
                 THEN 'self' ELSE w2.owner_kind END \
              FROM ledger_entries e2 JOIN wallets w2 ON w2.wallet_id = e2.wallet_id \
              WHERE e2.ledger_id = e.ledger_id AND e2.line <> e.line ORDER BY e2.line LIMIT 1) \
             FROM wallets w JOIN ledger_entries e ON e.wallet_id = w.wallet_id \
             JOIN ledger_transactions t ON t.ledger_id = e.ledger_id \
             WHERE {holder} AND w.currency = ?2 \
             AND (?3 IS NULL OR w.kind = ?3) \
             AND (?4 IS NULL OR t.sequence < ?4 OR (t.sequence = ?4 AND e.line < ?5)) \
             ORDER BY t.sequence DESC, e.line DESC LIMIT ?6"
        ))
        .map_err(integrity)?;
    let rows = stmt
        .query_map(
            params![
                id,
                currency.as_str(),
                kind.map(AccountKind::as_str),
                seq,
                line,
                limit
            ],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, Option<String>>(7)?,
                ))
            },
        )
        .map_err(integrity)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(integrity)?;
    let bad = |what: &str| Fault::Integrity(format!("stored ledger entry has an invalid {what}"));
    rows.into_iter()
        .map(
            |(ledger, sequence, line, kind, amount, reason, at, other)| {
                Ok(HistoryEntry {
                    ledger,
                    sequence: u64::try_from(sequence).map_err(|_| bad("sequence"))?,
                    line: u32::try_from(line).map_err(|_| bad("line"))?,
                    kind: kind
                        .as_deref()
                        .and_then(|k| AccountKind::parse(k).ok())
                        .ok_or_else(|| bad("account kind"))?,
                    amount,
                    counterparty: other
                        .as_deref()
                        .and_then(counterparty)
                        .ok_or_else(|| bad("counterparty"))?,
                    reason,
                    at_ms: at.saturating_mul(1000),
                })
            },
        )
        .collect::<Result<Vec<_>, Fault>>()
}
