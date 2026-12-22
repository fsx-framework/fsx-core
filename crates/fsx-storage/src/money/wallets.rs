// SPDX-License-Identifier: GPL-3.0-only
//! Wallet lookup and lazy opening by owner. A character or a group has one
//! wallet per account kind; the clearing wallet (issuance) and the sink
//! (charges) one per currency. A wallet that does not exist yet holds zero
//! and opens in the transaction of its first posting, so a declined call
//! writes no wallet.

use crate::cached::Cached;
use crate::identity::{expect_one, integrity};
use crate::tx::Transaction;
use fsx_core::outcome::Fault;
use fsx_domain::economy::Currency;
use fsx_domain::groups::{Grade, GroupId};
use fsx_domain::joint::JointAccountId;
use fsx_domain::money::AccountKind;
use fsx_types::CharacterId;
use rusqlite::{Connection, OptionalExtension, params};

/// Whose wallet.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Owner<'a> {
    Character(&'a CharacterId, AccountKind),
    Group(&'a GroupId, AccountKind),
    /// A joint account, always in the default kind.
    Account(&'a JointAccountId, AccountKind),
    Clearing,
    Sink,
}

/// A wallet as read: its ID once opened, and its balance (zero before).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Held {
    pub(crate) id: Option<i64>,
    pub(crate) balance: i64,
}

/// The wallet of `owner` in `currency`.
pub(crate) fn held(conn: &Connection, owner: Owner<'_>, currency: Currency) -> Result<Held, Fault> {
    let c = currency.as_str();
    // Cached statements: every refresh of `balance` or `accounts` and most
    // money writes read wallets this way.
    let pair = |r: &rusqlite::Row<'_>| Ok((r.get(0)?, r.get(1)?));
    let row: Option<(i64, i64)> = match owner {
        Owner::Character(id, kind) => conn
            .prepare_cached(
                "SELECT wallet_id, balance FROM wallets WHERE owner_kind = 'character' \
                 AND character_id = ?1 AND currency = ?2 AND kind = ?3",
            )
            .and_then(|mut st| st.query_row(params![id.as_str(), c, kind.as_str()], pair)),
        Owner::Group(id, kind) => conn
            .prepare_cached(
                "SELECT wallet_id, balance FROM wallets WHERE owner_kind = 'group' \
                 AND group_id = ?1 AND currency = ?2 AND kind = ?3",
            )
            .and_then(|mut st| st.query_row(params![id.as_str(), c, kind.as_str()], pair)),
        Owner::Account(id, _) => conn
            .prepare_cached(
                "SELECT wallet_id, balance FROM wallets WHERE owner_kind = 'account' \
                 AND account_id = ?1 AND currency = ?2",
            )
            .and_then(|mut st| st.query_row(params![id.as_str(), c], pair)),
        Owner::Clearing => conn
            .prepare_cached(
                "SELECT wallet_id, balance FROM wallets WHERE owner_kind = 'clearing' AND currency = ?1",
            )
            .and_then(|mut st| st.query_row([c], pair)),
        Owner::Sink => conn
            .prepare_cached(
                "SELECT wallet_id, balance FROM wallets WHERE owner_kind = 'sink' AND currency = ?1",
            )
            .and_then(|mut st| st.query_row([c], pair)),
    }
    .optional()
    .map_err(integrity)?;
    Ok(match row {
        Some((id, balance)) => Held {
            id: Some(id),
            balance,
        },
        None => Held {
            id: None,
            balance: 0,
        },
    })
}

/// Open the zero wallet of `owner`.
pub(crate) fn open(
    tx: &Transaction<'_>,
    owner: Owner<'_>,
    currency: Currency,
    now: i64,
) -> Result<i64, Fault> {
    let c = currency.as_str();
    expect_one(match owner {
        Owner::Character(id, kind) => tx.execute_cached(
            "INSERT INTO wallets (owner_kind, character_id, kind, currency, balance, opened_at) \
             VALUES ('character', ?1, ?2, ?3, 0, ?4)",
            params![id.as_str(), kind.as_str(), c, now],
        ),
        Owner::Group(id, kind) => tx.execute_cached(
            "INSERT INTO wallets (owner_kind, group_id, kind, currency, balance, opened_at) \
             VALUES ('group', ?1, ?2, ?3, 0, ?4)",
            params![id.as_str(), kind.as_str(), c, now],
        ),
        Owner::Account(id, kind) => tx.execute_cached(
            "INSERT INTO wallets (owner_kind, account_id, kind, currency, balance, opened_at) \
             VALUES ('account', ?1, ?2, ?3, 0, ?4)",
            params![id.as_str(), kind.as_str(), c, now],
        ),
        Owner::Clearing => tx.execute_cached(
            "INSERT INTO wallets (owner_kind, currency, balance, opened_at) \
             VALUES ('clearing', ?1, 0, ?2)",
            params![c, now],
        ),
        Owner::Sink => tx.execute_cached(
            "INSERT INTO wallets (owner_kind, currency, balance, opened_at) \
             VALUES ('sink', ?1, 0, ?2)",
            params![c, now],
        ),
    })?;
    Ok(tx.last_insert_rowid())
}

/// The ID of the wallet read as `held`, opening it now if it was missing.
pub(crate) fn ensure(
    tx: &Transaction<'_>,
    owner: Owner<'_>,
    currency: Currency,
    held: &Held,
    now: i64,
) -> Result<i64, Fault> {
    match held.id {
        Some(id) => Ok(id),
        None => open(tx, owner, currency, now),
    }
}

/// Whether `character` exists and is active.
pub(crate) fn active(conn: &Connection, character: &CharacterId) -> Result<bool, Fault> {
    conn.query_row_cached(
        "SELECT count(*) FROM characters WHERE character_id = ?1 AND status = 'active'",
        [character.as_str()],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n == 1)
    .map_err(integrity)
}

/// Whether `character` takes part in the economy: active, with its
/// default-kind wallet in `currency` (opened at creation, or by an
/// opening for a character from before the module). Other kinds open on
/// their first posting.
pub(crate) fn member(
    conn: &Connection,
    character: &CharacterId,
    currency: Currency,
    default: AccountKind,
) -> Result<bool, Fault> {
    Ok(active(conn, character)?
        && held(conn, Owner::Character(character, default), currency)?
            .id
            .is_some())
}

/// The character's grade in `group`, if it is a member.
pub(crate) fn grade_of(
    conn: &Connection,
    character: &CharacterId,
    group: &GroupId,
) -> Result<Option<Grade>, Fault> {
    let grade: Option<u32> = conn
        .query_row_cached(
            "SELECT grade FROM character_groups WHERE character_id = ?1 AND group_id = ?2",
            params![character.as_str(), group.as_str()],
            |r| r.get(0),
        )
        .optional()
        .map_err(integrity)?;
    grade
        .map(|g| Grade::new(g).map_err(|_| Fault::Integrity("stored grade is invalid".into())))
        .transpose()
}

/// The character's primary group and its grade there, if it has one.
pub(crate) fn primary(
    conn: &Connection,
    character: &CharacterId,
) -> Result<Option<(GroupId, Grade)>, Fault> {
    let row: Option<(String, u32)> = conn
        .query_row_cached(
            "SELECT p.group_id, g.grade FROM character_primary_groups p \
             JOIN character_groups g ON g.character_id = p.character_id AND g.group_id = p.group_id \
             WHERE p.character_id = ?1 AND p.group_type = 'job'",
            [character.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(integrity)?;
    row.map(|(g, n)| {
        let bad = || Fault::Integrity("stored primary membership is invalid".into());
        Ok((
            GroupId::parse(&g).map_err(|_| bad())?,
            Grade::new(n).map_err(|_| bad())?,
        ))
    })
    .transpose()
}
