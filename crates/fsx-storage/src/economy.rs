// SPDX-License-Identifier: GPL-3.0-only
//! Wallets, the double-entry ledger and transfers in SQLite.
//!
//! `money.transfer` follows the ordered operation algorithm of
//! `identity.rs`: receipt lookup first, era check, then the business plan,
//! one sequence per new terminal outcome, guarded balance updates, balanced
//! postings, audit and a receipt, committed once. It moves one account kind
//! between two characters: the default kind unless the input names another
//! transferable one. The opening issuance is an offline operator write under
//! the world lock: idempotent by a stable per-character grant key, audited,
//! drawn from the clearing wallet down to its configured floor, and credited
//! to the default kind. Account kinds, pay, charges, group accounts,
//! invoices and payroll are in `crate::money`.

use crate::StorageError;
use crate::cached::Cached;
use crate::identity::{
    Entry, SqliteStorage, commit, expect_one, find, integrity, next_sequence, outside_era, receipt,
    record,
};
use crate::money::Money;
use crate::money::wallets::{self, Owner};
use crate::tx::Transaction;
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::{Actor, Scope};
use fsx_domain::economy::{Currency, Floor, Transfer, WalletState, plan_issue};
use fsx_domain::money::{AccountKind, WALLET_MAX, plan_pair};
use fsx_types::{Amount, Balance, CharacterId, EraId, ErrorCode, OperatorName, ReceiptReason};
use rusqlite::{Connection, OptionalExtension, params};
use std::sync::Arc;

/// The configured economy: one currency, the clearing wallet's floor and
/// the account kinds, group accounts and payroll (`crate::money::Money`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub currency: Currency,
    pub floor: Floor,
    pub money: Arc<Money>,
}

impl Settings {
    /// The economy without `[economy.accounts]`: the single wallet is the
    /// default kind `bank`, transferable, as it always was.
    pub fn new(currency: Currency, floor: Floor) -> Settings {
        Settings {
            currency,
            floor,
            money: Arc::new(Money::implicit()),
        }
    }

    /// These settings with `money` for kinds, group accounts and payroll.
    pub fn with_money(mut self, money: Money) -> Settings {
        self.money = Arc::new(money);
        self
    }

    /// The kind the `balance` field, payroll and invoices use.
    pub fn default_kind(&self) -> AccountKind {
        self.money.kinds.default_kind()
    }
}

/// The ledger ID of the transaction created under durable `sequence`.
pub fn ledger_id(sequence: i64) -> String {
    format!("tx{sequence}")
}

/// Open a character's zero wallet in the default kind. Runs inside
/// `character.create`; other kinds open on their first posting.
pub(crate) fn open_wallet(
    tx: &Transaction<'_>,
    character: &CharacterId,
    settings: &Settings,
    now: i64,
) -> Result<i64, Fault> {
    wallets::open(
        tx,
        Owner::Character(character, settings.default_kind()),
        settings.currency,
        now,
    )
}

pub(crate) struct Wallet {
    pub(crate) id: i64,
    pub(crate) state: WalletState,
}

pub(crate) fn stored_balance(balance: i64) -> Result<Balance, Fault> {
    u64::try_from(balance)
        .ok()
        .and_then(|b| Balance::new(b).ok())
        .ok_or_else(|| Fault::Integrity("stored wallet balance is out of range".into()))
}

/// A character's wallet of `kind` in `currency`, if it has one. For kinds
/// that never go negative: the default kind, which purchases and openings
/// use.
pub(crate) fn character_wallet(
    conn: &Connection,
    character: &CharacterId,
    currency: Currency,
    kind: AccountKind,
) -> Result<Option<Wallet>, Fault> {
    let held = wallets::held(conn, Owner::Character(character, kind), currency)?;
    held.id
        .map(|id| {
            Ok(Wallet {
                id,
                state: WalletState {
                    currency,
                    balance: stored_balance(held.balance)?,
                },
            })
        })
        .transpose()
}

/// One posting: a guarded move of a wallet from `before` to `after`.
pub(crate) struct Line {
    pub(crate) wallet: i64,
    pub(crate) before: i64,
    pub(crate) after: i64,
}

/// Apply balanced postings to `ledger` and prove the transaction balances
/// before commit.
pub(crate) fn post(tx: &Transaction<'_>, ledger: &str, lines: &[Line]) -> Result<(), Fault> {
    for (n, l) in (1i64..).zip(lines) {
        let amount = l
            .after
            .checked_sub(l.before)
            .filter(|a| *a != 0)
            .ok_or_else(|| Fault::Integrity("posting amount is zero or overflows".into()))?;
        expect_one(tx.execute_cached(
            "UPDATE wallets SET balance = ?1 WHERE wallet_id = ?2 AND balance = ?3",
            params![l.after, l.wallet, l.before],
        ))?;
        expect_one(tx.execute_cached(
            "INSERT INTO ledger_entries (ledger_id, line, wallet_id, amount) VALUES (?1, ?2, ?3, ?4)",
            params![ledger, n, l.wallet, amount],
        ))?;
    }
    let (count, sum): (i64, i64) = tx
        .query_row_cached(
            "SELECT count(*), coalesce(sum(amount), 0) FROM ledger_entries WHERE ledger_id = ?1",
            [ledger],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(integrity)?;
    if count < 2 || sum != 0 {
        return Err(Fault::Integrity(format!(
            "ledger transaction {ledger} does not balance"
        )));
    }
    Ok(())
}

pub(crate) fn signed(b: Balance) -> Result<i64, Fault> {
    i64::try_from(b.get()).map_err(|_| Fault::Integrity("balance exceeds i64".into()))
}

/// The sequence the next `record` will allocate. The single writer holds
/// the transaction, so it cannot change before `record` runs.
pub(crate) fn peek_sequence(tx: &Transaction<'_>) -> Result<i64, Fault> {
    let last: i64 = tx
        .query_row_cached(
            "SELECT last_sequence FROM world WHERE singleton = 1",
            [],
            |r| r.get(0),
        )
        .map_err(integrity)?;
    last.checked_add(1)
        .ok_or_else(|| Fault::Integrity("sequence overflow".into()))
}

pub(crate) fn not_enabled() -> Refusal {
    Refusal::new(ErrorCode::Unsupported, "the economy module is not enabled")
}

/// Decide a transfer of `kind` in this order: unknown or closed recipient,
/// insufficient funds down to the kind's floor, destination overflow. Wallets
/// not opened yet hold zero.
type Planned = Result<(wallets::Held, wallets::Held, [i64; 4]), ReceiptReason>;

fn plan_kind_transfer(
    tx: &Transaction<'_>,
    payer: &CharacterId,
    input: &Transfer,
    kind: AccountKind,
    floor: i64,
    currency: Currency,
    default: AccountKind,
) -> Result<Planned, Fault> {
    if !wallets::member(tx, &input.to, currency, default)? {
        return Ok(Err(ReceiptReason::RecipientUnavailable));
    }
    let from = wallets::held(tx, Owner::Character(payer, kind), currency)?;
    let to = wallets::held(tx, Owner::Character(&input.to, kind), currency)?;
    Ok(
        plan_pair(from.balance, floor, to.balance, WALLET_MAX, input.amount)
            .map(|(a, b)| (from, to, [a.before, a.after, b.before, b.after])),
    )
}

pub(crate) fn transfer(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &Transfer,
    now: i64,
) -> Result<Answer, Fault> {
    let Some(settings) = s.economy() else {
        return Ok(Err(not_enabled()));
    };
    let default = settings.default_kind();
    let input = input.normalized(default);
    let kind = input.kind.unwrap_or(default);
    let Some(def) = settings.money.kinds.get(&kind).cloned() else {
        return Ok(Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "kind is not a configured account kind",
        )));
    };
    if !def.transferable {
        return Ok(Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "this account kind is not transferable",
        )));
    }
    let intent = input.intent();
    let low = s.low_space();
    let tx = match s.begin()? {
        Ok(tx) => tx,
        Err(r) => return Ok(Err(r)),
    };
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
    let Actor::Character(payer_id) = &scope.actor else {
        return Err(Fault::Integrity(
            "money.transfer without a ready character".into(),
        ));
    };
    if input.check_payer(payer_id).is_err() {
        return Ok(Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "a character cannot transfer to itself",
        )));
    }
    let entry = |status, reason, result| Entry {
        command: "money.transfer",
        version: input.version(),
        intent: Some(&intent),
        status,
        reason,
        result,
        subject: Some(input.to.as_str()),
    };
    let row = match plan_kind_transfer(
        &tx,
        payer_id,
        &input,
        kind,
        def.floor,
        settings.currency,
        default,
    )? {
        Err(reason) => record(
            &tx,
            scope,
            era,
            &entry(Status::Declined, Some(reason), None),
            now,
        )?,
        Ok((from, to, [from_before, from_after, to_before, to_after])) => {
            let sequence = peek_sequence(&tx)?;
            let ledger = ledger_id(sequence);
            let mut result = serde_json::json!({
                "amount": input.amount.to_string(),
                "currency": settings.currency.as_str(),
                "ledgerId": ledger,
            });
            if input.kind.is_some() {
                result["kind"] = kind.as_str().into();
            }
            let result = result.to_string();
            let row = record(
                &tx,
                scope,
                era,
                &entry(Status::Committed, None, Some(&result)),
                now,
            )?;
            if row.sequence != sequence {
                return Err(Fault::Integrity(
                    "sequence moved inside a transaction".into(),
                ));
            }
            crate::money::insert_ledger(
                &tx,
                &ledger,
                sequence,
                Some(row.key_id),
                input.reason.as_str(),
                settings.currency,
                now,
            )?;
            let from_id = wallets::ensure(
                &tx,
                Owner::Character(payer_id, kind),
                settings.currency,
                &from,
                now,
            )?;
            let to_id = wallets::ensure(
                &tx,
                Owner::Character(&input.to, kind),
                settings.currency,
                &to,
                now,
            )?;
            post(
                &tx,
                &ledger,
                &[
                    Line {
                        wallet: from_id,
                        before: from_before,
                        after: from_after,
                    },
                    Line {
                        wallet: to_id,
                        before: to_before,
                        after: to_after,
                    },
                ],
            )?;
            row
        }
    };
    commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}

pub(crate) fn balance(
    s: &mut SqliteStorage,
    character: &CharacterId,
) -> Result<Result<WalletState, Refusal>, Fault> {
    let Some(settings) = s.economy() else {
        return Ok(Err(not_enabled()));
    };
    Ok(Ok(
        match character_wallet(
            s.connection(),
            character,
            settings.currency,
            settings.default_kind(),
        )? {
            Some(w) => w.state,
            // No wallet in this currency holds nothing.
            None => WalletState {
                currency: settings.currency,
                balance: stored_balance(0)?,
            },
        },
    ))
}

/// Refuse a world whose wallets hold a currency other than the configured
/// one. A change of currency needs a reviewed migration, never a config edit.
pub fn check_currency(conn: &Connection, currency: Currency) -> Result<(), StorageError> {
    let other: Option<String> = conn
        .query_row_cached(
            "SELECT currency FROM wallets WHERE currency <> ?1 ORDER BY wallet_id LIMIT 1",
            [currency.as_str()],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| StorageError::failed("wallet currency", e))?;
    match other {
        None => Ok(()),
        Some(c) => {
            let shown =
                Currency::parse(&c).map_or("an invalid currency".to_owned(), |c| c.to_string());
            Err(StorageError::refused(format!(
                "world wallets hold {shown} but economy.currency is {currency}; a currency change needs a reviewed migration"
            )))
        }
    }
}

/// The result of an opening issuance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opening {
    pub character: CharacterId,
    pub amount: Amount,
    pub currency: Currency,
    pub ledger_id: String,
    pub sequence: i64,
    /// False when this grant already existed with the same amount and reason.
    pub created: bool,
    /// The clearing wallet's balance after the call.
    pub clearing: i64,
}

/// The stable grant key of a character's opening in `currency`.
pub fn grant_key(character: &CharacterId, currency: Currency) -> String {
    format!("opening:{currency}:{}", character.as_str())
}

/// A bounded, printable operator reason.
pub fn check_reason(reason: &str) -> Result<(), StorageError> {
    if reason.is_empty()
        || reason.len() > 120
        || reason.trim() != reason
        || reason.chars().any(char::is_control)
    {
        return Err(StorageError::refused(
            "reason must be 1 to 120 bytes of trimmed, printable text",
        ));
    }
    Ok(())
}

fn fault(e: Fault) -> StorageError {
    StorageError::Failed(e.to_string())
}

/// Issue a character's starter money in account kind `kind` inside the
/// `character.create` transaction: an `opening` from the clearing wallet with
/// reason `starter`, its own sequence and grant key, audited as
/// `character.starter`. The kind's wallet opens here if the creation did not
/// open it.
pub(crate) fn starter_money(
    tx: &Transaction<'_>,
    settings: &Settings,
    character: &CharacterId,
    kind: &AccountKind,
    amount: Amount,
    now: i64,
) -> Result<(), Fault> {
    let currency = settings.currency;
    let key = format!(
        "starter:{currency}:{}:{}",
        kind.as_str(),
        character.as_str()
    );
    let (clearing_id, clearing) = clearing_wallet(tx, currency, now)?;
    let owner = Owner::Character(character, *kind);
    let held = wallets::held(tx, owner, currency)?;
    let wallet_id = wallets::ensure(tx, owner, currency, &held, now)?;
    let before = stored_balance(held.balance)?;
    let plan = plan_issue(clearing, settings.floor, before, amount)
        .map_err(|e| Fault::Integrity(format!("starter money refused: {e}")))?;
    let sequence = next_sequence(tx)?;
    let ledger = ledger_id(sequence);
    expect_one(tx.execute_cached(
        "INSERT INTO ledger_transactions \
         (ledger_id, sequence, key_id, grant_key, code, reason, currency, created_at) \
         VALUES (?1, ?2, NULL, ?3, 'opening', 'starter', ?4, ?5)",
        params![ledger, sequence, key, currency.as_str(), now],
    ))?;
    post(
        tx,
        &ledger,
        &[
            Line {
                wallet: clearing_id,
                before: plan.clearing_before,
                after: plan.clearing_after,
            },
            Line {
                wallet: wallet_id,
                before: signed(plan.recipient_before)?,
                after: signed(plan.recipient_after)?,
            },
        ],
    )?;
    expect_one(tx.execute_cached(
        "INSERT INTO audit_events (sequence, action, subject, at, operator) \
         VALUES (NULL, 'character.starter', ?1, ?2, NULL)",
        params![ledger, now],
    ))?;
    Ok(())
}

/// Check that the clearing wallet can cover `amount` down to `settings.floor`.
pub(crate) fn can_issue_starter(
    tx: &Transaction<'_>,
    settings: &Settings,
    amount: Amount,
) -> Result<bool, Fault> {
    let clearing: Option<i64> = tx
        .query_row_cached(
            "SELECT balance FROM wallets WHERE owner_kind = 'clearing' AND currency = ?1",
            [settings.currency.as_str()],
            |r| r.get(0),
        )
        .optional()
        .map_err(integrity)?;
    let before = stored_balance(0)?;
    Ok(plan_issue(clearing.unwrap_or(0), settings.floor, before, amount).is_ok())
}

pub(crate) fn clearing_wallet(
    tx: &Transaction<'_>,
    currency: Currency,
    now: i64,
) -> Result<(i64, i64), Fault> {
    let held = wallets::held(tx, Owner::Clearing, currency)?;
    let id = wallets::ensure(tx, Owner::Clearing, currency, &held, now)?;
    Ok((id, held.balance))
}

/// Who an opening credits: a character's wallet or a merchant's
/// settlement wallet.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Holder<'a> {
    Character(&'a CharacterId),
    Merchant(&'a fsx_domain::shop::MerchantId),
}

impl Holder<'_> {
    fn kind(self) -> &'static str {
        match self {
            Holder::Character(_) => "character",
            Holder::Merchant(_) => "merchant",
        }
    }

    /// The stable grant key. Character IDs are tokens without a colon, so
    /// the two forms never collide.
    fn grant_key(self, currency: Currency) -> String {
        match self {
            Holder::Character(c) => grant_key(c, currency),
            Holder::Merchant(m) => format!("opening:{currency}:merchant:{}", m.as_str()),
        }
    }

    fn exists(self, tx: &Transaction<'_>) -> Result<bool, StorageError> {
        let (sql, id) = match self {
            Holder::Character(c) => (
                "SELECT count(*) FROM characters WHERE character_id = ?1 AND status = 'active'",
                c.as_str(),
            ),
            Holder::Merchant(m) => (
                "SELECT count(*) FROM merchants WHERE merchant_id = ?1",
                m.as_str(),
            ),
        };
        tx.query_row_cached(sql, [id], |r| r.get::<_, i64>(0))
            .map(|n| n == 1)
            .map_err(|e| StorageError::failed("opening", e))
    }

    /// The holder's wallet in `currency`, opened at zero if missing. A
    /// character's opening goes to its default kind.
    fn wallet(
        self,
        tx: &Transaction<'_>,
        settings: &Settings,
        now: i64,
    ) -> Result<(i64, Balance), Fault> {
        let currency = settings.currency;
        let found = match self {
            Holder::Character(c) => character_wallet(tx, c, currency, settings.default_kind())?,
            Holder::Merchant(m) => merchant_wallet(tx, m, currency)?,
        };
        Ok(match (found, self) {
            (Some(w), _) => (w.id, w.state.balance),
            (None, Holder::Character(c)) => {
                (open_wallet(tx, c, settings, now)?, stored_balance(0)?)
            }
            (None, Holder::Merchant(m)) => (
                open_merchant_wallet(tx, m, currency, now)?,
                stored_balance(0)?,
            ),
        })
    }
}

/// A merchant's settlement wallet in `currency`, if it has one.
pub(crate) fn merchant_wallet(
    conn: &Connection,
    merchant: &fsx_domain::shop::MerchantId,
    currency: Currency,
) -> Result<Option<Wallet>, Fault> {
    let row: Option<(i64, i64)> = conn
        .query_row_cached(
            "SELECT wallet_id, balance FROM wallets \
             WHERE owner_kind = 'merchant' AND merchant_id = ?1 AND currency = ?2",
            params![merchant.as_str(), currency.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(integrity)?;
    row.map(|(id, balance)| {
        Ok(Wallet {
            id,
            state: WalletState {
                currency,
                balance: stored_balance(balance)?,
            },
        })
    })
    .transpose()
}

/// Open a merchant's zero settlement wallet. The merchant must exist.
pub(crate) fn open_merchant_wallet(
    tx: &Transaction<'_>,
    merchant: &fsx_domain::shop::MerchantId,
    currency: Currency,
    now: i64,
) -> Result<i64, Fault> {
    expect_one(tx.execute_cached(
        "INSERT INTO wallets (owner_kind, character_id, merchant_id, currency, balance, opened_at) \
         VALUES ('merchant', NULL, ?1, ?2, 0, ?3)",
        params![merchant.as_str(), currency.as_str(), now],
    ))?;
    Ok(tx.last_insert_rowid())
}

/// What an opening wrote, or found already written.
pub(crate) struct Opened {
    pub(crate) ledger_id: String,
    pub(crate) sequence: i64,
    pub(crate) created: bool,
    pub(crate) clearing: i64,
}

/// Issue a character's opening balance from the clearing wallet, once per
/// character and currency. Offline only: the caller holds the world lock.
/// Repeating the same grant returns it unchanged; a different amount or
/// reason under the same grant key is refused.
pub fn open_balance(
    conn: &mut Connection,
    settings: &Settings,
    character: &CharacterId,
    amount: Amount,
    reason: &str,
    operator: &OperatorName,
    now: i64,
) -> Result<Opening, StorageError> {
    let o = open_for(
        conn,
        settings,
        Holder::Character(character),
        amount,
        reason,
        operator,
        now,
    )?;
    Ok(Opening {
        character: character.clone(),
        amount,
        currency: settings.currency,
        ledger_id: o.ledger_id,
        sequence: o.sequence,
        created: o.created,
        clearing: o.clearing,
    })
}

/// One audited opening for `holder`, idempotent by its grant key. The
/// audit event names `operator`, who is not part of the key: a repeat by
/// anyone answers with the original grant.
pub(crate) fn open_for(
    conn: &mut Connection,
    settings: &Settings,
    holder: Holder<'_>,
    amount: Amount,
    reason: &str,
    operator: &OperatorName,
    now: i64,
) -> Result<Opened, StorageError> {
    crate::offline::grant(conn, |tx| {
        let o = open_for_in(tx, settings, holder, amount, reason, operator, now)?;
        let created = o.created;
        Ok((o, created))
    })
}

/// [`open_for`] inside the caller's transaction, which commits it, or
/// rolls it back with everything before it on a refusal.
pub(crate) fn open_for_in(
    tx: &Transaction<'_>,
    settings: &Settings,
    holder: Holder<'_>,
    amount: Amount,
    reason: &str,
    operator: &OperatorName,
    now: i64,
) -> Result<Opened, StorageError> {
    check_reason(reason)?;
    if crate::money::sync::unassigned(tx)? {
        return Err(StorageError::refused(
            "this world has wallets without an account kind; run fsx-server migrate --apply \
             or serve once with the economy module to assign them",
        ));
    }
    let currency = settings.currency;
    let key = holder.grant_key(currency);
    if !holder.exists(tx)? {
        return Err(StorageError::refused(match holder {
            Holder::Character(c) => crate::characters::unknown(c.as_str()),
            Holder::Merchant(_) => "no merchant has that ID in this world".into(),
        }));
    }
    let existing: Option<(String, i64, String, i64)> = tx
        .query_row_cached(
            "SELECT t.ledger_id, t.sequence, t.reason, e.amount FROM ledger_transactions t \
             JOIN ledger_entries e ON e.ledger_id = t.ledger_id \
             JOIN wallets w ON w.wallet_id = e.wallet_id AND w.owner_kind = ?2 \
             WHERE t.grant_key = ?1",
            params![&key, holder.kind()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(|e| StorageError::failed("opening", e))?;
    let (clearing_id, clearing) = clearing_wallet(tx, currency, now).map_err(fault)?;
    if let Some((ledger_id, sequence, stored_reason, stored_amount)) = existing {
        if u64::try_from(stored_amount).ok() != Some(amount.get()) || stored_reason != reason {
            return Err(StorageError::refused(format!(
                "this {} already has a different opening grant; correct it with a compensating transaction",
                holder.kind()
            )));
        }
        return Ok(Opened {
            ledger_id,
            sequence,
            created: false,
            clearing,
        });
    }
    let (wallet_id, before) = holder.wallet(tx, settings, now).map_err(fault)?;
    let plan = plan_issue(clearing, settings.floor, before, amount)
        .map_err(|e| StorageError::refused(e.to_string()))?;
    let sequence = next_sequence(tx).map_err(fault)?;
    let ledger = ledger_id(sequence);
    tx.execute_cached(
        "INSERT INTO ledger_transactions \
         (ledger_id, sequence, key_id, grant_key, code, reason, currency, created_at) \
         VALUES (?1, ?2, NULL, ?3, 'opening', ?4, ?5, ?6)",
        params![ledger, sequence, key, reason, currency.as_str(), now],
    )
    .map_err(|e| StorageError::failed("opening ledger", e))?;
    post(
        tx,
        &ledger,
        &[
            Line {
                wallet: clearing_id,
                before: plan.clearing_before,
                after: plan.clearing_after,
            },
            Line {
                wallet: wallet_id,
                before: signed(plan.recipient_before).map_err(fault)?,
                after: signed(plan.recipient_after).map_err(fault)?,
            },
        ],
    )
    .map_err(fault)?;
    tx.execute_cached(
        "INSERT INTO audit_events (sequence, action, subject, at, operator) \
         VALUES (NULL, 'money.opening', ?1, ?2, ?3)",
        params![ledger, now, operator.as_str()],
    )
    .map_err(|e| StorageError::failed("opening audit", e))?;
    Ok(Opened {
        ledger_id: ledger,
        sequence,
        created: true,
        clearing: plan.clearing_after,
    })
}
