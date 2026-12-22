// SPDX-License-Identifier: GPL-3.0-only
//! Joint accounts in SQLite: `accounts.create`, the member changes, deposits,
//! withdrawals and transfers, and the reads.
//!
//! An account is a row of `joint_accounts` (its ID is `acc` and the
//! sequence of its creation), its members with their roles, and a wallet of
//! owner kind `account` in the world's default kind, opened by its first
//! posting like every wallet. Money moves through the ordered operation
//! algorithm of `money/mod.rs`: one ledger transaction per committed call,
//! balanced, so conservation and reconcile hold as for every wallet. An
//! account the actor is not a member of answers exactly as an unknown one,
//! `INVALID_ARGUMENT`, so accounts stay private; a transfer may still name
//! any account as its destination.

use super::wallets::{self, Held, Owner};
use super::{Begun, Head, actor, begin, commit_plain, commit_posted, decline, settings};
use crate::cached::Cached;
use crate::economy::{Line, Settings};
use crate::identity::{SqliteStorage, commit, expect_one, integrity, receipt};
use crate::tx::Transaction;
use fsx_core::money::{HistoryEntry, JointView, MoneyOutcome};
use fsx_core::outcome::{Fault, Refusal};
use fsx_core::storage::Scope;
use fsx_domain::economy::Currency;
use fsx_domain::joint::{
    CREATE_VERSION, ChangeMember, CreateJoint, JointAccountId, JointMove, JointRole, JointSettings,
    JointTarget, JointTransfer, MEMBER_VERSION, MOVE_VERSION, MemberFacts, TRANSFER_VERSION,
};
use fsx_domain::money::{Direction, Step, WALLET_MAX, plan_pair};
use fsx_domain::profile::{NumberKind, NumberPattern};
use fsx_types::{CharacterId, EraId, ErrorCode, ReceiptReason};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;

/// The public number kind joint accounts draw from.
pub const NUMBER_KIND: &str = "account";

fn unknown() -> Refusal {
    Refusal::new(ErrorCode::InvalidArgument, "unknown account")
}

fn bad(what: &str) -> Fault {
    Fault::Integrity(format!("stored joint account has an invalid {what}"))
}

macro_rules! fresh {
    ($begun:expr) => {
        match $begun {
            Begun::Answered(a) => return Ok(MoneyOutcome::only(a)),
            Begun::Fresh { tx } => tx,
        }
    };
}

fn refused(r: Refusal) -> Result<MoneyOutcome, Fault> {
    Ok(MoneyOutcome::only(Err(r)))
}

/// `character`'s role in `account`, if a member.
fn role_of(
    conn: &Connection,
    account: &JointAccountId,
    character: &CharacterId,
) -> Result<Option<JointRole>, Fault> {
    let role: Option<String> = conn
        .prepare_cached(
            "SELECT role FROM joint_members WHERE account_id = ?1 AND character_id = ?2",
        )
        .and_then(|mut st| {
            st.query_row(params![account.as_str(), character.as_str()], |r| r.get(0))
                .optional()
        })
        .map_err(integrity)?;
    role.map(|r| JointRole::parse(&r).map_err(|_| bad("role")))
        .transpose()
}

fn count(conn: &Connection, sql: &str, arg: &str) -> Result<u32, Fault> {
    let n: i64 = conn
        .query_row_cached(sql, [arg], |r| r.get(0))
        .map_err(integrity)?;
    u32::try_from(n).map_err(|_| bad("count"))
}

/// Memberships a character holds, owned ones included.
fn holds(conn: &Connection, character: &CharacterId) -> Result<u32, Fault> {
    count(
        conn,
        "SELECT count(*) FROM joint_members WHERE character_id = ?1",
        character.as_str(),
    )
}

fn exists(conn: &Connection, account: &JointAccountId) -> Result<bool, Fault> {
    conn.query_row_cached(
        "SELECT EXISTS (SELECT 1 FROM joint_accounts WHERE account_id = ?1)",
        [account.as_str()],
        |r| r.get(0),
    )
    .map_err(integrity)
}

/// The pattern of public numbers of kind `account`, if configured, and a
/// random start in it.
fn number_pattern(s: &mut SqliteStorage) -> Option<(NumberPattern, u128)> {
    let kind = NumberKind::parse(NUMBER_KIND).ok()?;
    let pattern = s
        .identity_ext
        .numbers
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, p)| p.clone())?;
    Some((pattern, s.identity_entropy.draw()))
}

/// A free public number from `pattern`, or `None` when it is exhausted.
fn new_number(
    tx: &Transaction<'_>,
    pattern: &NumberPattern,
    start: u128,
) -> Result<Option<String>, Fault> {
    Ok(crate::identity_ext::available_number(pattern, start, |n| {
        crate::identity_ext::number_taken(tx, NUMBER_KIND, n.as_str())
    })?
    .ok()
    .map(|n| n.as_str().to_owned()))
}

/// `accounts.create`.
pub(crate) fn create(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &CreateJoint,
    joint: JointSettings,
    now: i64,
) -> Result<MoneyOutcome, Fault> {
    if let Err(r) = settings(s) {
        return refused(r);
    }
    let me = actor(scope)?.clone();
    let intent = input.intent();
    let numbers = number_pattern(s);
    let tx = fresh!(begin(s, scope, era, &intent)?);
    let head = Head {
        command: "accounts.create",
        version: CREATE_VERSION,
        intent: &intent,
        subject: me.as_str(),
    };
    let planned = input.plan(holds(&tx, &me)?, joint);
    // A configured number kind with every number issued declines.
    let number = match (&planned, &numbers) {
        (Ok(()), Some((pattern, start))) => match new_number(&tx, pattern, *start)? {
            Some(n) => Ok(Some(n)),
            None => Err(ReceiptReason::LimitExceeded),
        },
        _ => Ok(None),
    };
    let row = match planned.and(number) {
        Err(reason) => decline(&tx, scope, era, &head, reason, now)?,
        Ok(number) => {
            let mut account = None;
            let row = commit_plain(
                &tx,
                scope,
                era,
                &head,
                |sequence| {
                    let id = JointAccountId::from_sequence(u64::try_from(sequence).unwrap_or(0));
                    let mut v = json!({"accountId": id.as_str(), "label": input.label.as_str()});
                    if let Some(n) = &number {
                        v["number"] = n.as_str().into();
                    }
                    account = Some(id);
                    v
                },
                now,
            )?;
            let id = account.ok_or_else(|| bad("ID"))?;
            expect_one(tx.execute_cached(
                "INSERT INTO joint_accounts (account_id, number, label, owner_id, key_id, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![id.as_str(), number, input.label.as_str(), me.as_str(), row.key_id, now],
            ))?;
            member_write(&tx, row.key_id, &id, &me, None, Some(JointRole::Owner), now)?;
            row
        }
    };
    commit(tx)?;
    Ok(MoneyOutcome::only(Ok(receipt(&scope.operation, &row)?)))
}

/// Write one membership change and its journal row.
fn member_write(
    tx: &Transaction<'_>,
    key_id: i64,
    account: &JointAccountId,
    character: &CharacterId,
    before: Option<JointRole>,
    after: Option<JointRole>,
    now: i64,
) -> Result<(), Fault> {
    let (a, c) = (account.as_str(), character.as_str());
    match (before, after) {
        (None, Some(r)) => expect_one(tx.execute_cached(
            "INSERT INTO joint_members (account_id, character_id, role) VALUES (?1, ?2, ?3)",
            params![a, c, r.as_str()],
        ))?,
        (Some(_), Some(r)) => expect_one(tx.execute_cached(
            "UPDATE joint_members SET role = ?3 WHERE account_id = ?1 AND character_id = ?2",
            params![a, c, r.as_str()],
        ))?,
        (Some(_), None) => expect_one(tx.execute_cached(
            "DELETE FROM joint_members WHERE account_id = ?1 AND character_id = ?2",
            params![a, c],
        ))?,
        (None, None) => return Err(bad("membership change")),
    }
    expect_one(tx.execute_cached(
        "INSERT INTO joint_member_changes (key_id, account_id, character_id, role, at) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![key_id, a, c, after.map(JointRole::as_str), now],
    ))
}

/// `accounts.addMember`, `accounts.setRole` and `accounts.removeMember`.
pub(crate) fn change_member(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &ChangeMember,
    joint: JointSettings,
    now: i64,
) -> Result<MoneyOutcome, Fault> {
    let settings = match settings(s) {
        Ok(v) => v,
        Err(r) => return refused(r),
    };
    let me = actor(scope)?.clone();
    let intent = input.intent();
    let tx = fresh!(begin(s, scope, era, &intent)?);
    let Some(mine) = role_of(&tx, &input.account, &me)? else {
        return refused(unknown());
    };
    let head = Head {
        command: input.command(),
        version: MEMBER_VERSION,
        intent: &intent,
        subject: input.account.as_str(),
    };
    let member = role_of(&tx, &input.account, &input.character)?;
    let facts = MemberFacts {
        actor: mine,
        member,
        member_active: wallets::member(
            &tx,
            &input.character,
            settings.currency,
            settings.default_kind(),
        )?,
        member_holds: holds(&tx, &input.character)?,
        members: count(
            &tx,
            "SELECT count(*) FROM joint_members WHERE account_id = ?1",
            input.account.as_str(),
        )?,
    };
    let row = match input.plan(&me, facts, joint) {
        Err(reason) => decline(&tx, scope, era, &head, reason, now)?,
        Ok(after) => {
            let row = commit_plain(
                &tx,
                scope,
                era,
                &head,
                |_| {
                    json!({
                        "accountId": input.account.as_str(),
                        "characterId": input.character.as_str(),
                        "role": after.map(JointRole::as_str),
                    })
                },
                now,
            )?;
            member_write(
                &tx,
                row.key_id,
                &input.account,
                &input.character,
                member,
                after,
                now,
            )?;
            row
        }
    };
    commit(tx)?;
    Ok(MoneyOutcome::only(Ok(receipt(&scope.operation, &row)?)))
}

/// One posting of a planned step on a wallet that may open now.
fn line(
    tx: &Transaction<'_>,
    owner: Owner<'_>,
    currency: Currency,
    held: &Held,
    step: Step,
    now: i64,
) -> Result<Line, Fault> {
    Ok(Line {
        wallet: wallets::ensure(tx, owner, currency, held, now)?,
        before: step.before,
        after: step.after,
    })
}

/// Post `amount` from one owner to another under a committed receipt, or
/// decline with the plan's refusal. Returns the receipt row.
#[allow(clippy::too_many_arguments)]
fn post_pair(
    tx: &Transaction<'_>,
    scope: &Scope,
    era: &EraId,
    head: &Head<'_>,
    settings: &Settings,
    (from, to): (Owner<'_>, Owner<'_>),
    planned: Result<fsx_types::Amount, ReceiptReason>,
    reason: &str,
    result: impl FnOnce(&str) -> serde_json::Value,
    now: i64,
) -> Result<(crate::identity::Row, bool), Fault> {
    let currency = settings.currency;
    let a = wallets::held(tx, from, currency)?;
    let b = wallets::held(tx, to, currency)?;
    let steps = planned.and_then(|amount| plan_pair(a.balance, 0, b.balance, WALLET_MAX, amount));
    Ok(match steps {
        Err(r) => (decline(tx, scope, era, head, r, now)?, false),
        Ok((x, y)) => {
            let lines = [
                line(tx, from, currency, &a, x, now)?,
                line(tx, to, currency, &b, y, now)?,
            ];
            let (row, _) =
                commit_posted(tx, scope, era, head, result, reason, currency, &lines, now)?;
            (row, true)
        }
    })
}

/// `accounts.deposit` and `accounts.withdraw`.
pub(crate) fn joint_move(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &JointMove,
    now: i64,
) -> Result<MoneyOutcome, Fault> {
    let settings = match settings(s) {
        Ok(v) => v,
        Err(r) => return refused(r),
    };
    let me = actor(scope)?.clone();
    let intent = input.intent();
    let tx = fresh!(begin(s, scope, era, &intent)?);
    let Some(role) = role_of(&tx, &input.account, &me)? else {
        return refused(unknown());
    };
    let head = Head {
        command: input.command(),
        version: MOVE_VERSION,
        intent: &intent,
        subject: input.account.as_str(),
    };
    let default = settings.default_kind();
    let mine = Owner::Character(&me, default);
    let theirs = Owner::Account(&input.account, default);
    let pair = match input.direction {
        Direction::Deposit => (mine, theirs),
        Direction::Withdraw => (theirs, mine),
    };
    let (row, posted) = post_pair(
        &tx,
        scope,
        era,
        &head,
        &settings,
        pair,
        input.allowed(role).map(|()| input.amount),
        input.ledger_reason(),
        |ledger| {
            json!({
                "accountId": input.account.as_str(),
                "direction": input.direction.as_str(),
                "amount": input.amount.to_string(),
                "currency": settings.currency.as_str(),
                "ledgerId": ledger,
            })
        },
        now,
    )?;
    commit(tx)?;
    Ok(MoneyOutcome {
        answer: Ok(receipt(&scope.operation, &row)?),
        affected: if posted { vec![me] } else { Vec::new() },
        events: Vec::new(),
    })
}

/// Where a transfer's money goes, resolved: a character in the economy or
/// a joint account, or `None` when no such holder exists.
enum Resolved {
    Character(CharacterId),
    Account(JointAccountId),
}

fn resolve(
    conn: &Connection,
    settings: &Settings,
    to: &JointTarget,
) -> Result<Option<Resolved>, Fault> {
    let member = |c: CharacterId| -> Result<Option<Resolved>, Fault> {
        Ok(
            wallets::member(conn, &c, settings.currency, settings.default_kind())?
                .then_some(Resolved::Character(c)),
        )
    };
    match to {
        JointTarget::Character(c) => member(c.clone()),
        JointTarget::Account(a) => Ok(exists(conn, a)?.then(|| Resolved::Account(a.clone()))),
        JointTarget::Number(n) => {
            let account: Option<String> = conn
                .query_row_cached(
                    "SELECT account_id FROM joint_accounts WHERE number = ?1",
                    [n.as_str()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(integrity)?;
            if let Some(a) = account {
                return Ok(Some(Resolved::Account(
                    JointAccountId::parse(&a).map_err(|_| bad("ID"))?,
                )));
            }
            let character: Option<String> = conn
                .query_row_cached(
                    "SELECT character_id FROM character_numbers WHERE kind = ?1 AND value = ?2",
                    params![NUMBER_KIND, n.as_str()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(integrity)?;
            match character {
                Some(c) => member(CharacterId::parse(&c).map_err(|_| bad("number holder"))?),
                None => Ok(None),
            }
        }
    }
}

/// `accounts.transfer`.
pub(crate) fn transfer(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &JointTransfer,
    now: i64,
) -> Result<MoneyOutcome, Fault> {
    let settings = match settings(s) {
        Ok(v) => v,
        Err(r) => return refused(r),
    };
    let me = actor(scope)?.clone();
    let intent = input.intent();
    let tx = fresh!(begin(s, scope, era, &intent)?);
    let Some(role) = role_of(&tx, &input.account, &me)? else {
        return refused(unknown());
    };
    let head = Head {
        command: "accounts.transfer",
        version: TRANSFER_VERSION,
        intent: &intent,
        subject: input.account.as_str(),
    };
    let target = resolve(&tx, &settings, &input.to)?;
    let planned = if !role.withdraws() {
        Err(ReceiptReason::PolicyDenied)
    } else {
        match &target {
            Some(Resolved::Account(a)) if *a == input.account => {
                Err(ReceiptReason::RecipientUnavailable)
            }
            Some(_) => Ok(input.amount),
            None => Err(ReceiptReason::RecipientUnavailable),
        }
    };
    let default = settings.default_kind();
    let from = Owner::Account(&input.account, default);
    // A placeholder destination for a declined plan: never posted.
    let to = match &target {
        Some(Resolved::Character(c)) => Owner::Character(c, default),
        Some(Resolved::Account(a)) => Owner::Account(a, default),
        None => Owner::Account(&input.account, default),
    };
    let (row, posted) = post_pair(
        &tx,
        scope,
        era,
        &head,
        &settings,
        (from, to),
        planned,
        input.reason.as_str(),
        |ledger| {
            let mut v = json!({
                "accountId": input.account.as_str(),
                "amount": input.amount.to_string(),
                "currency": settings.currency.as_str(),
                "reason": input.reason.as_str(),
                "ledgerId": ledger,
            });
            match &target {
                Some(Resolved::Character(c)) => v["toCharacterId"] = c.as_str().into(),
                Some(Resolved::Account(a)) => v["toAccountId"] = a.as_str().into(),
                None => {}
            }
            v
        },
        now,
    )?;
    commit(tx)?;
    let affected = match (&target, posted) {
        (Some(Resolved::Character(c)), true) => vec![c.clone()],
        _ => Vec::new(),
    };
    Ok(MoneyOutcome {
        answer: Ok(receipt(&scope.operation, &row)?),
        affected,
        events: Vec::new(),
    })
}

/// `accounts.list` and `accounts.get`: the actor's accounts with its role
/// and their balance; one of them with every member.
pub(crate) fn views(
    s: &SqliteStorage,
    character: &CharacterId,
    one: Option<&JointAccountId>,
) -> Result<Result<Vec<JointView>, Refusal>, Fault> {
    let settings = match settings(s) {
        Ok(v) => v,
        Err(r) => return Ok(Err(r)),
    };
    let conn = s.connection();
    type Raw = (String, Option<String>, String, String, String);
    let mut stmt = conn
        .prepare_cached(
            "SELECT a.account_id, a.number, a.label, a.owner_id, m.role FROM joint_members m \
             JOIN joint_accounts a ON a.account_id = m.account_id \
             WHERE m.character_id = ?1 AND (?2 IS NULL OR a.account_id = ?2) \
             ORDER BY a.created_at, a.account_id",
        )
        .map_err(integrity)?;
    let rows: Vec<Raw> = stmt
        .query_map(
            params![character.as_str(), one.map(JointAccountId::as_str)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .map_err(integrity)?
        .collect::<Result<_, _>>()
        .map_err(integrity)?;
    if one.is_some() && rows.is_empty() {
        return Ok(Err(unknown()));
    }
    let mut out = Vec::with_capacity(rows.len());
    for (id, number, label, owner, role) in rows {
        let account = JointAccountId::parse(&id).map_err(|_| bad("ID"))?;
        let balance = wallets::held(
            conn,
            Owner::Account(&account, settings.default_kind()),
            settings.currency,
        )?
        .balance;
        let members = if one.is_some() {
            members(conn, &account)?
        } else {
            Vec::new()
        };
        out.push(JointView {
            account,
            number,
            label,
            owner: CharacterId::parse(&owner).map_err(|_| bad("owner"))?,
            role: JointRole::parse(&role).map_err(|_| bad("role"))?,
            balance,
            currency: settings.currency,
            members,
        });
    }
    Ok(Ok(out))
}

fn members(
    conn: &Connection,
    account: &JointAccountId,
) -> Result<Vec<(CharacterId, JointRole)>, Fault> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT character_id, role FROM joint_members WHERE account_id = ?1 \
             ORDER BY character_id",
        )
        .map_err(integrity)?;
    let rows: Vec<(String, String)> = stmt
        .query_map([account.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(integrity)?
        .collect::<Result<_, _>>()
        .map_err(integrity)?;
    rows.into_iter()
        .map(|(c, r)| {
            Ok((
                CharacterId::parse(&c).map_err(|_| bad("member"))?,
                JointRole::parse(&r).map_err(|_| bad("role"))?,
            ))
        })
        .collect()
}

/// `accounts.history`: for any member.
pub(crate) fn history(
    s: &SqliteStorage,
    character: &CharacterId,
    account: &JointAccountId,
    before: Option<(u64, u32)>,
    limit: u32,
) -> Result<Result<Vec<HistoryEntry>, Refusal>, Fault> {
    let settings = match settings(s) {
        Ok(v) => v,
        Err(r) => return Ok(Err(r)),
    };
    if role_of(s.connection(), account, character)?.is_none() {
        return Ok(Err(unknown()));
    }
    super::history::entries(
        s.connection(),
        super::history::ACCOUNT,
        account.as_str(),
        settings.currency,
        None,
        before,
        limit,
    )
    .map(Ok)
}

/// Independent checks for `fsx-server reconcile`.
pub(crate) const CHECKS: &[(&str, &str)] = &[
    (
        // Each account has its one owner, its creator; each membership is
        // the latest change of its journal, and each journal row has its
        // committed receipt.
        "jointMembersMatchTheirJournal",
        "SELECT a.account_id FROM joint_accounts a WHERE (SELECT count(*) FROM joint_members m \
           WHERE m.account_id = a.account_id AND m.role = 'owner' AND m.character_id = a.owner_id) <> 1 \
         UNION ALL SELECT c.account_id || ':' || c.character_id FROM joint_member_changes c \
         WHERE c.change_id = (SELECT max(change_id) FROM joint_member_changes l \
             WHERE l.account_id = c.account_id AND l.character_id = c.character_id) \
           AND c.role IS NOT (SELECT m.role FROM joint_members m \
             WHERE m.account_id = c.account_id AND m.character_id = c.character_id) \
         UNION ALL SELECT m.account_id || ':' || m.character_id FROM joint_members m \
         WHERE NOT EXISTS (SELECT 1 FROM joint_member_changes c \
           WHERE c.account_id = m.account_id AND c.character_id = m.character_id) \
         UNION ALL SELECT CAST(c.change_id AS TEXT) FROM joint_member_changes c \
         LEFT JOIN operation_receipts r ON r.key_id = c.key_id \
         WHERE r.status IS NOT 'committed' \
           OR r.command NOT IN ('accounts.create', 'accounts.addMember', 'accounts.setRole', \
             'accounts.removeMember') \
         ORDER BY 1",
    ),
    (
        // An account wallet belongs to an account, holds the default kind
        // and moves only by joint account calls, each one transaction.
        "jointWalletsMoveOnlyByAccountCalls",
        "SELECT CAST(w.wallet_id AS TEXT) FROM wallets w WHERE w.owner_kind = 'account' AND ( \
           w.balance < 0 OR w.kind IS NOT (SELECT default_kind FROM economy_world) \
           OR NOT EXISTS (SELECT 1 FROM joint_accounts a WHERE a.account_id = w.account_id)) \
         UNION ALL SELECT e.ledger_id FROM ledger_entries e JOIN wallets w ON w.wallet_id = e.wallet_id \
         JOIN ledger_transactions t ON t.ledger_id = e.ledger_id \
         LEFT JOIN operation_receipts r ON r.key_id = t.key_id \
         WHERE w.owner_kind = 'account' AND (t.code <> 'transfer' \
           OR r.command NOT IN ('accounts.deposit', 'accounts.withdraw', 'accounts.transfer')) \
         ORDER BY 1",
    ),
    (
        // Each committed joint money call posted one balanced transaction
        // of its amount, with a debit of the source account (a withdrawal
        // or transfer) or a credit of it (a deposit).
        "jointCallsMatchTheirLedger",
        "SELECT CAST(r.sequence AS TEXT) FROM operation_receipts r \
         WHERE r.command IN ('accounts.deposit', 'accounts.withdraw', 'accounts.transfer') \
         AND r.status = 'committed' AND ( \
           (SELECT count(*) FROM ledger_transactions t WHERE t.key_id = r.key_id) <> 1 \
           OR (r.pruned_at IS NULL AND NOT EXISTS (SELECT 1 FROM ledger_transactions t \
             JOIN ledger_entries e ON e.ledger_id = t.ledger_id \
             JOIN wallets w ON w.wallet_id = e.wallet_id \
             WHERE t.key_id = r.key_id AND w.owner_kind = 'account' \
             AND w.account_id = json_extract(r.intent, '$[2]') \
             AND e.amount = CASE r.command WHEN 'accounts.deposit' THEN 1 ELSE -1 END \
               * CAST(json_extract(r.intent, CASE r.command WHEN 'accounts.transfer' \
                 THEN '$[5]' ELSE '$[3]' END) AS INTEGER)))) \
         ORDER BY r.sequence",
    ),
];

/// Joint account totals for a reconcile report.
pub(crate) const TOTALS: &[(&str, &str)] = &[
    ("jointAccounts", "SELECT count(*) FROM joint_accounts"),
    ("jointMembers", "SELECT count(*) FROM joint_members"),
];
