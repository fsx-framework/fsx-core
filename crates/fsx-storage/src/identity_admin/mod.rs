// SPDX-License-Identifier: GPL-3.0-only
//! Licences, anti-cheat bans, token matching, character admin, account
//! references and account data in SQLite. Every
//! durable command follows the receipt algorithm of `identity.rs`:
//! receipt lookup first, era check, then the business plan, one sequence
//! per new terminal outcome, guarded writes, commit once.
//!
//! Hardware tokens arrive as SHA-256 digests and are stored as HMACs
//! under the world's `token` key, so a stored digest identifies nothing
//! outside this world. They are never logged or returned. The account
//! reference is an HMAC of the account ID under the `account_ref` key.
//!
//! The schema is migration `IDENTITY_ADMIN_MIGRATION`.

mod account_data;
pub mod admin;
mod licenses;
pub mod reconcile;

use crate::cached::Cached;
use crate::identity::{SqliteStorage, commit, find, integrity, outside_era, receipt};
use crate::identity_ext::moderation::{BanRow, account_rank, ban_from_row};
use crate::tx::Transaction;
use fsx_core::admin::{
    AccountSlots, AdminStorage, Authority, BanSubject, IdentityEvent, LicenseHolder, LicenseView,
};
use fsx_core::identity::{BanView, DataEntry};
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::Scope;
use fsx_domain::admin::{
    BAN_ANY_VERSION, BanAny, ChangeLicense, ForceDelete, LicenseId, MAX_TOKENS, Rename, SetSlots,
    Slots, TokenHash,
};
use fsx_domain::data::{DataKey, Namespace, SetAccountData};
use fsx_domain::moderation::{BanId, may_ban};
use fsx_domain::profile::Lookup;
use fsx_types::{AccountId, CharacterId, EraId, ErrorCode};
use ring::hmac;
use rusqlite::{Connection, OptionalExtension, params};

/// The configured licences and token matching the storage applies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// `[licenses.<id>]` with their labels, ordered by ID. Empty: the
    /// `licenses` field is not projected and the calls are refused.
    pub licenses: Vec<(LicenseId, String)>,
    /// `[moderation] token_match`: a connection presenting a banned
    /// account's token meets that ban.
    pub token_match: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            licenses: Vec::new(),
            token_match: true,
        }
    }
}

/// The world's two keys (migration `IDENTITY_ADMIN_MIGRATION`).
#[derive(Clone)]
pub struct Keys {
    account_ref: hmac::Key,
    token: hmac::Key,
}

impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Keys(<redacted>)")
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl Keys {
    fn load(conn: &Connection) -> Result<Keys, Fault> {
        let key = |name: &str| -> Result<hmac::Key, Fault> {
            let bytes: Vec<u8> = conn
                .query_row_cached("SELECT key FROM world_keys WHERE name = ?1", [name], |r| {
                    r.get(0)
                })
                .map_err(integrity)?;
            if bytes.len() != 32 {
                return Err(Fault::Integrity("a world key is not 32 bytes".into()));
            }
            Ok(hmac::Key::new(hmac::HMAC_SHA256, &bytes))
        };
        Ok(Keys {
            account_ref: key("account_ref")?,
            token: key("token")?,
        })
    }

    /// `acct_` and 32 hex digits: 128 bits of the account ID's HMAC.
    pub(crate) fn account_ref(&self, account: &str) -> String {
        let tag = hmac::sign(&self.account_ref, account.as_bytes());
        format!("acct_{}", hex(&tag.as_ref()[..16]))
    }

    /// The stored form of a presented token digest.
    pub(crate) fn token(&self, token: &TokenHash) -> String {
        hex(hmac::sign(&self.token, token.as_str().as_bytes()).as_ref())
    }
}

fn bad(what: &str) -> Fault {
    Fault::Integrity(format!("invalid stored identity admin {what}"))
}

fn unsupported() -> Refusal {
    Refusal::new(ErrorCode::Unsupported, "no licence is configured")
}

/// The number of character slots set for `account` alone, if any.
fn own_slots(conn: &Connection, account: &str) -> rusqlite::Result<Option<u32>> {
    conn.query_row_cached(
        "SELECT slots FROM account_slots WHERE account_id = ?1",
        [account],
        |r| r.get::<_, u32>(0),
    )
    .optional()
}

/// The number of character slots of `account`: its own, or `everyone`.
pub(crate) fn slot_limit(
    conn: &Connection,
    account: &str,
    everyone: Slots,
) -> rusqlite::Result<u32> {
    Ok(own_slots(conn, account)?.unwrap_or(everyone.get()))
}

/// `character.create` into a slot above the account's own number.
pub(crate) fn beyond_slots() -> Refusal {
    Refusal::new(
        ErrorCode::InvalidArgument,
        "slot is beyond this account's character slots",
    )
}

/// Copy the account's token digests to a new ban.
pub(crate) fn snapshot_tokens(
    tx: &Transaction<'_>,
    ban: &BanId,
    account: &str,
) -> rusqlite::Result<usize> {
    tx.execute_cached(
        "INSERT INTO ban_tokens (ban_id, digest) \
         SELECT ?1, digest FROM account_tokens WHERE account_id = ?2",
        params![ban.as_str(), account],
    )
}

/// A durable command's transaction after the receipt lookup, era and
/// space checks: what every write here starts from.
pub(crate) struct Open<'a> {
    pub(crate) tx: Transaction<'a>,
}

impl Open<'_> {
    pub(crate) fn commit(self) -> Result<(), Fault> {
        commit(self.tx)
    }
}

/// Begin a durable command: `Err` carries an answer already decided (a
/// stored receipt, a reused ID, another era, low space).
pub(crate) fn open<'a>(
    s: &'a mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    intent: &str,
) -> Result<Result<Open<'a>, Answer>, Fault> {
    let low = s.low_space();
    let tx = match s.begin()? {
        Ok(tx) => tx,
        Err(r) => return Ok(Err(Err(r))),
    };
    if let Some(row) = find(&tx, scope)? {
        if row.status == "cancelled" || row.intent.as_deref() == Some(intent) {
            return Ok(Err(Ok(receipt(&scope.operation, &row)?)));
        }
        return Ok(Err(Err(Refusal::new(
            ErrorCode::IdConflict,
            "operation ID reused with different input",
        ))));
    }
    if scope.operation.era() != *era {
        return Ok(Err(Err(outside_era())));
    }
    if let Some(r) = low {
        return Ok(Err(Err(r)));
    }
    Ok(Ok(Open { tx }))
}

impl SqliteStorage {
    /// The world's keys, read once.
    pub(crate) fn keys(&mut self) -> Result<Keys, Fault> {
        if let Some(k) = &self.world_keys {
            return Ok(k.clone());
        }
        let keys = Keys::load(&self.conn)?;
        self.world_keys = Some(keys.clone());
        Ok(keys)
    }

    fn labelled(&self, records: Vec<fsx_domain::admin::LicenseRecord>) -> Vec<LicenseView> {
        records
            .into_iter()
            .filter_map(|record| {
                let label = self
                    .identity_admin
                    .licenses
                    .iter()
                    .find(|(id, _)| *id == record.license)?
                    .1
                    .clone();
                Some(LicenseView { record, label })
            })
            .collect()
    }
}

fn ban_any(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &BanAny,
    subject: &BanSubject,
    ban: &BanId,
    now_ms: i64,
) -> Result<Answer, Fault> {
    let keys = s.keys()?;
    let staff = s.identity_ext.staff.clone();
    let intent = input.intent();
    let op = match open(s, scope, era, &intent)? {
        Ok(op) => op,
        Err(a) => return Ok(a),
    };
    let account: Option<String> = match subject {
        BanSubject::Character(c) => op
            .tx
            .query_row_cached(
                "SELECT account_id FROM characters WHERE character_id = ?1",
                [c.as_str()],
                |r| r.get(0),
            )
            .optional()
            .map_err(integrity)?,
        BanSubject::Account(a) => op
            .tx
            .query_row_cached(
                "SELECT account_id FROM accounts WHERE account_id = ?1",
                [a.as_str()],
                |r| r.get(0),
            )
            .optional()
            .map_err(integrity)?,
    };
    let Some(account) = account else {
        return Ok(Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "ban target does not exist",
        )));
    };
    // Without a staff actor no staff account may be banned.
    if !may_ban(None, account_rank(&op.tx, &staff, &account)?) {
        return Ok(Err(Refusal::new(
            ErrorCode::Forbidden,
            "a staff account is banned only by staff",
        )));
    }
    let until_ms = input.duration.until(now_ms);
    let result = serde_json::json!({
        "banId": ban.as_str(),
        "until": until_ms.map(|t| t.to_string()),
        "accountRef": keys.account_ref(&account),
    })
    .to_string();
    let row = crate::identity::record(
        &op.tx,
        scope,
        era,
        &crate::identity::Entry {
            command: "moderation.banAny",
            version: BAN_ANY_VERSION,
            intent: Some(&intent),
            status: Status::Committed,
            reason: None,
            result: Some(&result),
            subject: Some(account.as_str()),
        },
        now_ms / 1000,
    )?;
    crate::identity::expect_one(op.tx.execute_cached(
        "INSERT INTO bans (ban_id, account_id, reason, created_at_ms, until_ms, key_id, operator) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
        params![
            ban.as_str(),
            account,
            input.reason.as_str(),
            now_ms,
            until_ms,
            row.key_id
        ],
    ))?;
    crate::identity::expect_one(op.tx.execute_cached(
        "INSERT INTO ban_evidence (ban_id, evidence) VALUES (?1, ?2)",
        params![ban.as_str(), input.evidence.as_str()],
    ))?;
    snapshot_tokens(&op.tx, ban, &account).map_err(integrity)?;
    op.commit()?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}

impl AdminStorage for SqliteStorage {
    fn account_ref(&mut self, account: &AccountId) -> Result<Option<String>, Fault> {
        Ok(Some(self.keys()?.account_ref(account.as_str())))
    }

    fn bind_tokens(
        &mut self,
        account: &AccountId,
        tokens: &[TokenHash],
        now_ms: i64,
    ) -> Result<(), Fault> {
        let keys = self.keys()?;
        let tx = self.begin()?.map_err(|r| Fault::Storage {
            condition: "busy",
            detail: r.message.to_string(),
        })?;
        {
            let mut upsert = tx
                .prepare_cached(
                    "INSERT INTO account_tokens (account_id, digest, first_seen_ms, last_seen_ms) \
                     VALUES (?1, ?2, ?3, ?3) ON CONFLICT (account_id, digest) DO UPDATE SET \
                     last_seen_ms = max(account_tokens.last_seen_ms, excluded.last_seen_ms)",
                )
                .map_err(integrity)?;
            for t in tokens.iter().take(MAX_TOKENS) {
                upsert
                    .execute(params![account.as_str(), keys.token(t), now_ms])
                    .map_err(integrity)?;
            }
        }
        // Keep the most recently seen 16.
        tx.execute_cached(
            "DELETE FROM account_tokens WHERE account_id = ?1 AND digest NOT IN \
             (SELECT digest FROM account_tokens WHERE account_id = ?1 \
              ORDER BY last_seen_ms DESC, digest LIMIT ?2)",
            params![account.as_str(), MAX_TOKENS as i64],
        )
        .map_err(integrity)?;
        tx.commit().map_err(integrity)
    }

    fn token_ban(&mut self, tokens: &[TokenHash], now_ms: i64) -> Result<Option<BanView>, Fault> {
        if !self.identity_admin.token_match || tokens.is_empty() {
            return Ok(None);
        }
        let keys = self.keys()?;
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT b.ban_id, b.account_id, b.reason, b.created_at_ms, b.until_ms, b.revoked_at_ms \
                 FROM ban_tokens t JOIN bans b ON b.ban_id = t.ban_id \
                 WHERE t.digest = ?1 AND b.revoked_at_ms IS NULL \
                 AND (b.until_ms IS NULL OR b.until_ms > ?2) \
                 ORDER BY (b.until_ms IS NULL) DESC, b.until_ms DESC, b.created_at_ms DESC, b.ban_id DESC \
                 LIMIT 1",
            )
            .map_err(integrity)?;
        let mut best: Option<BanView> = None;
        for t in tokens.iter().take(MAX_TOKENS) {
            let row: Option<BanRow> = stmt
                .query_row(params![keys.token(t), now_ms], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                })
                .optional()
                .map_err(integrity)?;
            let Some(row) = row else { continue };
            let found = ban_from_row(row, now_ms)?;
            // Permanent first, then the latest end, then the newest.
            let better = best
                .as_ref()
                .is_none_or(|b| match (b.until_ms, found.until_ms) {
                    (None, None) => found.created_at_ms > b.created_at_ms,
                    (None, Some(_)) => false,
                    (Some(_), None) => true,
                    (Some(x), Some(y)) => (y, found.created_at_ms) > (x, b.created_at_ms),
                });
            if better {
                best = Some(found);
            }
        }
        Ok(best)
    }

    fn mark_loaded(&mut self, character: &CharacterId) -> Result<bool, Fault> {
        let changed = self
            .conn
            .execute_cached(
                "UPDATE characters SET loaded = 1 WHERE character_id = ?1 AND loaded = 0",
                [character.as_str()],
            )
            .map_err(integrity)?;
        Ok(changed == 1)
    }

    fn account_slots(&mut self, account: &AccountId) -> Result<AccountSlots, Fault> {
        let own = own_slots(&self.conn, account.as_str()).map_err(integrity)?;
        let slots = match own {
            Some(n) => Slots::new(n).map_err(|_| bad("account slots"))?,
            None => self.identity_ext.character_slots,
        };
        Ok(AccountSlots {
            slots,
            own: own.is_some(),
        })
    }

    fn licenses(
        &mut self,
        character: &CharacterId,
    ) -> Result<Result<Vec<LicenseView>, Refusal>, Fault> {
        if self.identity_admin.licenses.is_empty() {
            return Ok(Err(unsupported()));
        }
        let records = licenses::stored(&self.conn, character)?;
        Ok(Ok(self.labelled(records)))
    }

    fn license_holder(
        &mut self,
        query: &Lookup,
    ) -> Result<Result<Option<LicenseHolder>, Refusal>, Fault> {
        if self.identity_admin.licenses.is_empty() {
            return Ok(Err(unsupported()));
        }
        let found = match fsx_core::identity::IdentityStorage::lookup(self, query)? {
            Ok(f) => f,
            Err(r) => return Ok(Err(r)),
        };
        let Some(found) = found else {
            return Ok(Ok(None));
        };
        let records = licenses::stored(&self.conn, &found.character)?;
        Ok(Ok(Some(LicenseHolder {
            licenses: self.labelled(records),
            character: found.character,
            display_name: found.display_name.as_str().to_owned(),
        })))
    }

    fn change_license(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &ChangeLicense,
        authority: Authority,
        now_ms: i64,
    ) -> Result<(Answer, Option<IdentityEvent>), Fault> {
        licenses::change(self, scope, era, input, authority, now_ms)
    }

    fn ban_any(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &BanAny,
        subject: &BanSubject,
        ban: &BanId,
        now_ms: i64,
    ) -> Result<Answer, Fault> {
        ban_any(self, scope, era, input, subject, ban, now_ms)
    }

    fn rename(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &Rename,
        selected: bool,
        now_ms: i64,
    ) -> Result<Answer, Fault> {
        admin::rename(self, scope, era, input, selected, now_ms)
    }

    fn force_delete(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &ForceDelete,
        selected: bool,
        now_ms: i64,
    ) -> Result<(Answer, Option<IdentityEvent>), Fault> {
        admin::force_delete(self, scope, era, input, selected, now_ms)
    }

    fn set_slots(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &SetSlots,
        now_ms: i64,
    ) -> Result<Answer, Fault> {
        admin::set_slots(self, scope, era, input, now_ms)
    }

    fn account_data_entries(
        &mut self,
        account: &AccountId,
        namespace: &Namespace,
        keys: Option<&[DataKey]>,
        after: Option<&DataKey>,
        limit: usize,
    ) -> Result<Result<Vec<DataEntry>, Refusal>, Fault> {
        account_data::entries(&self.conn, account, namespace, keys, after, limit).map(Ok)
    }

    fn account_data_set(
        &mut self,
        scope: &Scope,
        era: &EraId,
        account: &AccountId,
        input: &SetAccountData,
        now_ms: i64,
    ) -> Result<Answer, Fault> {
        account_data::set(self, scope, era, account, input, now_ms)
    }
}
