// SPDX-License-Identifier: GPL-3.0-only
//! The identity extensions in SQLite: profiles and public numbers, soft
//! deletion and the operator's restore, lookup, playtime, starter grants, the
//! character data store, session state and bans. Every durable command
//! follows the receipt algorithm of `identity.rs`: receipt lookup first, era
//! check, then the business plan, one sequence per new terminal outcome,
//! guarded writes, commit once.
//!
//! The schema is migration `IDENTITY_EXT_MIGRATION`.

// The implementations are kept close to their schema until the contract is
// complete, so every storage path can share the same receipt and fault rules.

pub mod moderation;
pub mod reconcile;
pub mod sync;

pub use sync::{Restored, restore_character, settle_playtime};

use crate::cached::Cached;
use crate::identity::{
    Entry, SqliteStorage, commit, expect_one, find, integrity, outside_era, receipt, record,
};
use crate::inventory::instances;
use crate::inventory::issue::grant_key;
use crate::tx::Transaction;
use fsx_core::identity::{
    BanFilter, BanView, CheckView, DataEntry, DataEvent, IdentityStorage, LookupView,
    ProfileDetails, SessionView,
};
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::Scope;
use fsx_domain::containers::{Bucket, Centimetres, Position};
use fsx_domain::data::{DataKey, DataVersion, Namespace, SetData, Write};
use fsx_domain::identity::{CreateCharacter, DisplayName, Slot};
use fsx_domain::inventory::{Change, ItemId};
use fsx_domain::moderation::{Ban, BanId, StaffDef, StaffIdentifier, Unban};
use fsx_domain::profile::{
    Date, DeleteCharacter, Gender, Height, Lookup, NamePart, Nationality, Profile, PublicNumber,
    SetProfile,
};
use fsx_domain::profile::{NumberKind, NumberPattern, STARTER, plan_starter};
use fsx_domain::session::{Heading, Placement, SaveSession, SetSessionState};
use fsx_types::Amount;
use fsx_types::{CharacterId, EraId, ErrorCode, ReceiptReason};
use rusqlite::{Connection, OptionalExtension, params};

/// `[identity.starter]`: what a new character receives in its creation
/// transaction, recorded as issuance with reason `starter`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Starter {
    /// Items in configuration order, each placed as an issuance is.
    pub items: Vec<(ItemId, u32)>,
    /// Minor units into each of the character's account kinds, from the
    /// clearing wallet, ordered by kind.
    pub money: Vec<(fsx_domain::money::AccountKind, Amount)>,
}

/// The configured identity extensions the storage applies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// Profile age and whether a character may be created without one.
    pub profile_age: fsx_domain::profile::AgeRule,
    pub profile_required: bool,
    /// `identity.character_slots`, for accounts without a number of their own.
    pub character_slots: fsx_domain::admin::Slots,
    /// `[identity.numbers.<kind>]`, ordered by kind.
    pub numbers: Vec<(NumberKind, NumberPattern)>,
    pub starter: Starter,
    /// `[staff.<role>]`, for ranks and `moderation.check`.
    pub staff: Vec<StaffDef>,
}

/// Where a new public number's walk starts: 128 random bits. The server
/// uses the operating system's secure source; tests may fix a sequence.
pub struct Entropy(Box<dyn FnMut() -> u128 + Send>);

impl Entropy {
    pub fn new(f: impl FnMut() -> u128 + Send + 'static) -> Entropy {
        Entropy(Box::new(f))
    }

    /// The operating system's secure random source. A failing source ends
    /// the process rather than issue a predictable start.
    pub fn system() -> Entropy {
        Entropy::new(|| {
            use ring::rand::SecureRandom;
            let mut bytes = [0u8; 16];
            if ring::rand::SystemRandom::new().fill(&mut bytes).is_err() {
                std::process::abort();
            }
            u128::from_be_bytes(bytes)
        })
    }

    pub(crate) fn draw(&mut self) -> u128 {
        (self.0)()
    }
}

impl std::fmt::Debug for Entropy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Entropy")
    }
}

type StoredProfileRow = (String, String, String, String, Option<String>, Option<u32>);

fn bad(what: &str) -> Fault {
    Fault::Integrity(format!("invalid stored identity {what}"))
}

/// Planned starter items for a new character, validated before `record`.
pub(crate) struct StarterItems {
    bag_id: i64,
    bag_version: fsx_domain::inventory::ContainerVersion,
    plans: Vec<(fsx_domain::inventory::Issue, Vec<Change>)>,
}

fn starter_issue(item: &ItemId, qty: u32) -> Result<fsx_domain::inventory::Issue, Fault> {
    Ok(fsx_domain::inventory::Issue {
        item: item.clone(),
        quantity: fsx_types::Quantity::new(qty).map_err(|_| bad("starter item quantity"))?,
        note: fsx_domain::inventory::Note::parse(STARTER).map_err(|_| bad("starter item note"))?,
    })
}

/// Validate `[identity.starter]` inside the `character.create` transaction
/// (after `on_character_created` opened the bag/wallet, before `record`).
pub(crate) fn plan_starter_grant(
    tx: &Transaction<'_>,
    settings: &Settings,
    modules: &crate::modules::Enabled,
    economy: Option<&crate::economy::Settings>,
    character: &CharacterId,
) -> Result<Result<Option<StarterItems>, Refusal>, Fault> {
    let items_plan = if settings.starter.items.is_empty() {
        None
    } else {
        if !modules.inventory {
            return Err(Fault::Integrity(
                "identity.starter.items requires the inventory module".into(),
            ));
        }
        let bag = crate::inventory::load_bag(tx, character)?.ok_or_else(|| bad("starter bag"))?;
        let mut specs = Vec::with_capacity(settings.starter.items.len());
        let mut grants = Vec::with_capacity(settings.starter.items.len());
        for (item, qty) in &settings.starter.items {
            let spec = crate::inventory::item_spec(tx, item)?
                .ok_or_else(|| Fault::Integrity(format!("starter item {item} is not defined")))?;
            specs.push((item.clone(), spec, *qty));
            grants.push(starter_issue(item, *qty)?);
        }
        // A unique item's units are minted from the grant key, as an
        // operator's issuance mints them.
        let mint = |item: &ItemId, qty| {
            let of = grants.iter().find(|g| g.item == *item);
            of.map(|g| instances::mint_all(&grant_key(character, g), qty))
                .unwrap_or_default()
        };
        let planned = match plan_starter(bag.contents.limits(), &specs, mint) {
            Ok(p) => p,
            Err(_) => {
                return Ok(Err(Refusal::new(
                    ErrorCode::PolicyDenied,
                    "configured starter items do not fit in a new character's bag",
                )));
            }
        };
        Some(StarterItems {
            bag_id: bag.id,
            bag_version: bag.version,
            plans: grants.into_iter().zip(planned).collect(),
        })
    };
    if !settings.starter.money.is_empty() {
        let Some(econ) = economy.filter(|_| modules.economy) else {
            return Err(Fault::Integrity(
                "identity.starter.money requires the economy module".into(),
            ));
        };
        // Every kind is configured (`check`); together they are issued
        // from the clearing wallet down to its floor.
        if let Some(kind) = settings
            .starter
            .money
            .iter()
            .map(|(k, _)| k)
            .find(|k| econ.money.kinds.get(k).is_none())
        {
            return Err(Fault::Integrity(format!(
                "identity.starter.money.{kind} is not a configured account kind"
            )));
        }
        let total = settings
            .starter
            .money
            .iter()
            .try_fold(0u64, |sum, (_, a)| sum.checked_add(a.get()))
            .and_then(|t| Amount::new(t).ok())
            .ok_or_else(|| bad("starter money total"))?;
        if !crate::economy::can_issue_starter(tx, econ, total)? {
            return Ok(Err(Refusal::new(
                ErrorCode::PolicyDenied,
                "clearing wallet floor cannot cover configured starter money",
            )));
        }
    }
    Ok(Ok(items_plan))
}

/// Apply the validated starter grant after the `character.create` receipt is
/// recorded (`create_key_id`), keeping one distinct `key_id` for the bag
/// version advance and one distinct sequence per starter money kind.
pub(crate) fn apply_starter_grant(
    tx: &Transaction<'_>,
    settings: &Settings,
    economy: Option<&crate::economy::Settings>,
    character: &CharacterId,
    items: Option<StarterItems>,
    create_key_id: i64,
    now: i64,
) -> Result<(), Fault> {
    if let Some(starter) = items {
        for (grant, changes) in starter.plans {
            let minted: Vec<_> = changes.iter().filter_map(|c| c.instance.clone()).collect();
            let empty = fsx_domain::items::Metadata::empty();
            instances::create(tx, &minted, &grant.item, &empty, create_key_id)?;
            crate::inventory::write_changes(tx, starter.bag_id, &changes)?;
            crate::inventory::insert_movement(
                tx,
                &crate::inventory::Movement {
                    key_id: create_key_id,
                    item: &grant.item,
                    quantity: grant.quantity.get(),
                    source: None,
                    destination: Some(starter.bag_id),
                    reason: Some(STARTER),
                    grant_key: Some(&grant_key(character, &grant)),
                    instances: &minted,
                },
            )?;
        }
        crate::inventory::advance(tx, starter.bag_id, starter.bag_version)?;
    }
    if !settings.starter.money.is_empty() {
        let econ = economy.ok_or_else(|| bad("starter economy settings"))?;
        for (kind, amount) in &settings.starter.money {
            crate::economy::starter_money(tx, econ, character, kind, *amount, now)?;
        }
    }
    Ok(())
}

/// Walk a pattern from a random starting point, returning an ordinary
/// policy refusal when every value has already been issued.
pub(crate) fn available_number(
    pattern: &NumberPattern,
    random: u128,
    mut taken: impl FnMut(&PublicNumber) -> Result<bool, Fault>,
) -> Result<Result<PublicNumber, Refusal>, Fault> {
    let space = pattern.space();
    let start = random % space;
    let mut index = start;
    loop {
        let number = pattern.render(index);
        if !taken(&number)? {
            return Ok(Ok(number));
        }
        index = (index + 1) % space;
        if index == start {
            return Ok(Err(Refusal::new(
                ErrorCode::PolicyDenied,
                "configured public number space is exhausted",
            )));
        }
    }
}

/// Whether a public number is issued: a character's of `kind`, or for kind
/// `account` also a joint account's, so a bank transfer by number names one
/// holder.
pub(crate) fn number_taken(conn: &Connection, kind: &str, number: &str) -> Result<bool, Fault> {
    conn.query_row_cached(
        "SELECT EXISTS (SELECT 1 FROM character_numbers WHERE kind = ?1 AND value = ?2) \
         OR (?1 = 'account' AND EXISTS (SELECT 1 FROM joint_accounts WHERE number = ?2))",
        params![kind, number],
        |r| r.get(0),
    )
    .map_err(integrity)
}

/// Rows that every character owns. Public numbers are allocated inside the
/// same transaction as creation, so a failed creation consumes no number.
pub(crate) fn initialize(
    tx: &Transaction<'_>,
    settings: &Settings,
    starts: &[u128],
    character: &CharacterId,
    profile: Option<&Profile>,
    now: i64,
) -> Result<Result<(), Refusal>, Fault> {
    if let Some(profile) = profile {
        expect_one(tx.execute_cached(
            "INSERT INTO character_profiles (character_id, first_name, last_name, birth_date, gender, nationality, height_cm, set_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![character.as_str(), profile.first.as_str(), profile.last.as_str(),
                profile.birth.to_string(), profile.gender.as_str(),
                profile.nationality.as_ref().map(|v| v.as_str()), profile.height.map(|h| h.get()), now],
        ))?;
    }
    expect_one(tx.execute_cached(
        "INSERT INTO character_playtime (character_id, playtime_ms) VALUES (?1, 0)",
        [character.as_str()],
    ))?;
    for ((kind, pattern), random) in settings.numbers.iter().zip(starts) {
        let number = match available_number(pattern, *random, |number| {
            number_taken(tx, kind.as_str(), number.as_str())
        })? {
            Ok(number) => number,
            Err(refusal) => return Ok(Err(refusal)),
        };
        expect_one(tx.execute_cached(
            "INSERT INTO character_numbers (kind, value, character_id, issued_at) VALUES (?1, ?2, ?3, ?4)",
            params![kind.as_str(), number.as_str(), character.as_str(), now],
        ))?;
    }
    Ok(Ok(()))
}

fn stored_profile(conn: &Connection, character: &CharacterId) -> Result<Option<Profile>, Fault> {
    let row: Option<StoredProfileRow> = conn
        .query_row_cached(
            "SELECT first_name, last_name, birth_date, gender, nationality, height_cm \
             FROM character_profiles WHERE character_id = ?1",
            [character.as_str()],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()
        .map_err(integrity)?;
    row.map(|(first, last, birth, gender, nationality, height)| {
        Ok(Profile {
            first: NamePart::parse(&first).map_err(|_| bad("first name"))?,
            last: NamePart::parse(&last).map_err(|_| bad("last name"))?,
            birth: Date::parse(&birth).map_err(|_| bad("birth date"))?,
            gender: Gender::parse(&gender).map_err(|_| bad("gender"))?,
            nationality: nationality
                .map(|v| Nationality::parse(&v).map_err(|_| bad("nationality")))
                .transpose()?,
            height: height
                .map(|v| Height::new(v).map_err(|_| bad("height")))
                .transpose()?,
        })
    })
    .transpose()
}

fn stored_numbers(
    conn: &Connection,
    character: &CharacterId,
) -> Result<Vec<(NumberKind, PublicNumber)>, Fault> {
    let mut statement = conn
        .prepare_cached(
            "SELECT kind, value FROM character_numbers WHERE character_id = ?1 ORDER BY kind",
        )
        .map_err(integrity)?;
    statement
        .query_map([character.as_str()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(integrity)?
        .map(|r| {
            let (kind, number) = r.map_err(integrity)?;
            Ok((
                NumberKind::parse(&kind).map_err(|_| bad("number kind"))?,
                PublicNumber::parse(&number).map_err(|_| bad("public number"))?,
            ))
        })
        .collect()
}

impl IdentityStorage for SqliteStorage {
    fn session_view(
        &mut self,
        character: &CharacterId,
    ) -> Result<Result<SessionView, Refusal>, Fault> {
        type Row = (
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<u32>,
            Option<u32>,
            Option<u32>,
            Option<u32>,
            bool,
            bool,
            i64,
        );
        // Cached: every refresh of `session` reads it.
        let row: Option<Row> = self.conn.prepare_cached(
            "SELECT pos_x, pos_y, pos_z, heading, bucket, health, armour, dead, last_stand, updated_at_ms \
             FROM character_sessions WHERE character_id = ?1",
        ).and_then(|mut st| st.query_row(
            [character.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?,
                r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?)),
        )).optional().map_err(integrity)?;
        let Some((x, y, z, heading, bucket, health, armour, dead, last_stand, updated_at_ms)) = row
        else {
            return Ok(Ok(SessionView::default()));
        };
        let placement = match (x, y, z, heading) {
            (Some(x), Some(y), Some(z), Some(h)) => Some(Placement {
                position: Position {
                    x: Centimetres::new(x).map_err(|_| bad("session x"))?,
                    y: Centimetres::new(y).map_err(|_| bad("session y"))?,
                    z: Centimetres::new(z).map_err(|_| bad("session z"))?,
                },
                heading: Heading::new(h).map_err(|_| bad("session heading"))?,
            }),
            (None, None, None, None) => None,
            _ => return Err(bad("partial session placement")),
        };
        Ok(Ok(SessionView {
            placement,
            bucket: bucket
                .map(|b| Bucket::new(b).map_err(|_| bad("session bucket")))
                .transpose()?,
            health,
            armour,
            dead,
            last_stand,
            updated_at_ms: Some(updated_at_ms),
        }))
    }

    fn session_save(
        &mut self,
        character: &CharacterId,
        input: &SaveSession,
        now_ms: i64,
    ) -> Result<Result<i64, Refusal>, Fault> {
        let last: Option<i64> = self
            .conn
            .query_row_cached(
                "SELECT saved_at_ms FROM character_sessions WHERE character_id = ?1",
                [character.as_str()],
                |r| r.get(0),
            )
            .optional()
            .map_err(integrity)?
            .flatten();
        if let Some(wait) = fsx_domain::session::save_wait(last, now_ms) {
            return Ok(Err(Refusal::new(
                ErrorCode::Overloaded,
                "session.save is limited to one write every five seconds",
            )
            .with_retry_after(wait)));
        }
        let position = input.placement.map(|p| p.position);
        let heading = input.placement.map(|p| p.heading.get());
        let changed = self.conn.execute_cached(
            "INSERT INTO character_sessions (character_id, pos_x, pos_y, pos_z, heading, bucket, health, armour, \
             dead, last_stand, updated_at_ms, saved_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, 0, ?9, ?9) \
             ON CONFLICT(character_id) DO UPDATE SET \
             pos_x = COALESCE(excluded.pos_x, character_sessions.pos_x), \
             pos_y = COALESCE(excluded.pos_y, character_sessions.pos_y), \
             pos_z = COALESCE(excluded.pos_z, character_sessions.pos_z), \
             heading = COALESCE(excluded.heading, character_sessions.heading), \
             bucket = COALESCE(excluded.bucket, character_sessions.bucket), \
             health = COALESCE(excluded.health, character_sessions.health), \
             armour = COALESCE(excluded.armour, character_sessions.armour), \
             updated_at_ms = excluded.updated_at_ms, saved_at_ms = excluded.saved_at_ms",
            params![character.as_str(), position.map(|p| p.x.get()), position.map(|p| p.y.get()),
                position.map(|p| p.z.get()), heading, input.bucket.map(|b| b.get()), input.health,
                input.armour, now_ms],
        ).map_err(integrity)?;
        if changed != 1 {
            return Err(bad("session save row count"));
        }
        Ok(Ok(now_ms))
    }

    fn session_set_state(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &SetSessionState,
        now_ms: i64,
    ) -> Result<Answer, Fault> {
        let intent = input.intent();
        let low = self.low_space();
        let tx = match self.begin()? {
            Ok(tx) => tx,
            Err(r) => return Ok(Err(r)),
        };
        if let Some(row) = find(&tx, scope)? {
            if row.status == "cancelled" || row.intent.as_deref() == Some(&intent) {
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
        let actor = match &scope.actor {
            fsx_core::storage::Actor::Character(c) => c,
            _ => return Err(bad("session actor")),
        };
        let current: Option<(bool, bool)> = tx
            .query_row_cached(
                "SELECT dead, last_stand FROM character_sessions WHERE character_id = ?1",
                [actor.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(integrity)?;
        let dead = input.dead.unwrap_or_else(|| current.is_some_and(|v| v.0));
        let last_stand = input
            .last_stand
            .unwrap_or_else(|| current.is_some_and(|v| v.1));
        expect_one(tx.execute_cached(
            "INSERT INTO character_sessions (character_id, dead, last_stand, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT(character_id) DO UPDATE SET \
             dead = excluded.dead, last_stand = excluded.last_stand, updated_at_ms = excluded.updated_at_ms",
            params![actor.as_str(), dead, last_stand, now_ms],
        ))?;
        let result = serde_json::json!({"dead": dead, "lastStand": last_stand, "updatedAt": now_ms.to_string()}).to_string();
        let row = record(
            &tx,
            scope,
            era,
            &Entry {
                command: "session.setState",
                version: fsx_domain::session::STATE_VERSION,
                intent: Some(&intent),
                status: Status::Committed,
                reason: None,
                result: Some(&result),
                subject: Some(actor.as_str()),
            },
            now_ms / 1000,
        )?;
        commit(tx)?;
        Ok(Ok(receipt(&scope.operation, &row)?))
    }

    fn data_entries(
        &mut self,
        character: &CharacterId,
        namespace: &Namespace,
        keys: Option<&[DataKey]>,
        after: Option<&DataKey>,
        limit: usize,
    ) -> Result<Result<Vec<DataEntry>, Refusal>, Fault> {
        let mut statement = self.conn.prepare_cached(
            "SELECT key, value, version FROM character_data WHERE character_id = ?1 AND namespace = ?2 \
             AND key > ?3 ORDER BY key LIMIT ?4",
        ).map_err(integrity)?;
        let rows: Vec<(String, String, i64)> = statement
            .query_map(
                params![
                    character.as_str(),
                    namespace.as_str(),
                    after.map_or("", DataKey::as_str),
                    i64::try_from(fsx_domain::data::MAX_KEYS).unwrap()
                ],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(integrity)?
            .collect::<Result<_, _>>()
            .map_err(integrity)?;
        rows.into_iter()
            .filter(|(key, _, _)| {
                keys.is_none_or(|wanted| wanted.iter().any(|k| k.as_str() == key))
            })
            .take(limit)
            .map(|(key, value, version)| {
                Ok(DataEntry {
                    key: DataKey::parse(&key).map_err(|_| bad("data key"))?,
                    value,
                    version: DataVersion::new(
                        u64::try_from(version).map_err(|_| bad("data version"))?,
                    )
                    .map_err(|_| bad("data version"))?,
                })
            })
            .collect::<Result<Vec<_>, Fault>>()
            .map(Ok)
    }

    fn data_set(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &SetData,
        now_ms: i64,
    ) -> Result<(Answer, Option<DataEvent>), Fault> {
        let intent = input.intent();
        let low = self.low_space();
        let tx = match self.begin()? {
            Ok(tx) => tx,
            Err(r) => return Ok((Err(r), None)),
        };
        if let Some(row) = find(&tx, scope)? {
            if row.status == "cancelled" || row.intent.as_deref() == Some(&intent) {
                return Ok((Ok(receipt(&scope.operation, &row)?), None));
            }
            return Ok((
                Err(Refusal::new(
                    ErrorCode::IdConflict,
                    "operation ID reused with different input",
                )),
                None,
            ));
        }
        if scope.operation.era() != *era {
            return Ok((Err(outside_era()), None));
        }
        if let Some(r) = low {
            return Ok((Err(r), None));
        }
        if scope.resource != input.namespace {
            return Err(bad("data namespace scope"));
        }
        let active: bool = tx.query_row_cached(
            "SELECT EXISTS (SELECT 1 FROM characters WHERE character_id = ?1 AND status = 'active')",
            [input.character.as_str()], |r| r.get(0),
        ).map_err(integrity)?;
        if !active {
            return Ok((
                Err(Refusal::new(
                    ErrorCode::InvalidArgument,
                    "no active character",
                )),
                None,
            ));
        }
        let current: Option<i64> = tx.query_row_cached(
            "SELECT version FROM character_data WHERE character_id = ?1 AND namespace = ?2 AND key = ?3",
            params![input.character.as_str(), input.namespace.as_str(), input.key.as_str()], |r| r.get(0),
        ).optional().map_err(integrity)?;
        let count: i64 = tx
            .query_row_cached(
                "SELECT count(*) FROM character_data WHERE character_id = ?1 AND namespace = ?2",
                params![input.character.as_str(), input.namespace.as_str()],
                |r| r.get(0),
            )
            .map_err(integrity)?;
        let last: Option<i64> = tx.query_row_cached(
            "SELECT last_version FROM character_data_namespaces WHERE character_id = ?1 AND namespace = ?2",
            params![input.character.as_str(), input.namespace.as_str()], |r| r.get(0),
        ).optional().map_err(integrity)?;
        let parse = |n: i64| {
            DataVersion::new(u64::try_from(n).map_err(|_| bad("data version"))?)
                .map_err(|_| bad("data version"))
        };
        let planned = input.plan(
            current.map(parse).transpose()?,
            count as usize,
            parse(last.unwrap_or(0))?,
        );
        let mut version = DataVersion::ABSENT;
        let mut changed = false;
        let (status, reason) = match planned {
            Err(reason) => (Status::Declined, Some(reason)),
            Ok(write) => {
                match write {
                    Write::Put(next) => {
                        if last.is_none() {
                            expect_one(tx.execute_cached(
                                "INSERT INTO character_data_namespaces (character_id, namespace, last_version) VALUES (?1, ?2, 0)",
                                params![input.character.as_str(), input.namespace.as_str()],
                            ))?;
                        }
                        expect_one(tx.execute_cached(
                            "UPDATE character_data_namespaces SET last_version = ?1 WHERE character_id = ?2 AND namespace = ?3 AND last_version = ?4",
                            params![next.get() as i64, input.character.as_str(), input.namespace.as_str(), last.unwrap_or(0)],
                        ))?;
                        // An update in place: the 64-key trigger fires on
                        // every insert, an upsert's too, and an update adds
                        // no key.
                        let sql = if current.is_some() {
                            "UPDATE character_data SET value = ?4, version = ?5, updated_at_ms = ?6 \
                             WHERE character_id = ?1 AND namespace = ?2 AND key = ?3"
                        } else {
                            "INSERT INTO character_data (character_id, namespace, key, value, version, updated_at_ms) \
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
                        };
                        expect_one(tx.execute_cached(
                            sql,
                            params![
                                    input.character.as_str(),
                                    input.namespace.as_str(),
                                    input.key.as_str(),
                                    input
                                        .value
                                        .as_ref()
                                        .ok_or_else(|| bad("planned value"))?
                                        .as_str(),
                                    next.get() as i64,
                                    now_ms
                                ],
                        ))?;
                        version = next;
                        changed = true;
                    }
                    Write::Delete => {
                        expect_one(tx.execute_cached(
                            "DELETE FROM character_data WHERE character_id = ?1 AND namespace = ?2 AND key = ?3 AND version = ?4",
                            params![input.character.as_str(), input.namespace.as_str(), input.key.as_str(), current],
                        ))?;
                        changed = true;
                    }
                    Write::Nothing => {}
                }
                (Status::Committed, None)
            }
        };
        let result = serde_json::json!({"version": version.to_string()}).to_string();
        let row = record(
            &tx,
            scope,
            era,
            &Entry {
                command: "data.set",
                version: fsx_domain::data::SET_VERSION,
                intent: Some(&intent),
                status,
                reason,
                result: (status == Status::Committed).then_some(result.as_str()),
                subject: Some(input.character.as_str()),
            },
            now_ms / 1000,
        )?;
        if changed {
            expect_one(tx.execute_cached(
                "INSERT INTO data_changes (key_id, character_id, namespace, key, version, at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![row.key_id, input.character.as_str(), input.namespace.as_str(),
                    input.key.as_str(), version.get() as i64, now_ms],
            ))?;
        }
        commit(tx)?;
        let event = changed.then(|| DataEvent {
            character: Some(input.character.clone()),
            namespace: input.namespace.clone(),
            key: input.key.clone(),
            version,
        });
        Ok((Ok(receipt(&scope.operation, &row)?), event))
    }

    fn shared_entries(
        &mut self,
        namespace: &Namespace,
        keys: &[DataKey],
        after: Option<&DataKey>,
        limit: usize,
    ) -> Result<Result<Vec<DataEntry>, Refusal>, Fault> {
        crate::world_data::entries(&self.conn, namespace, keys, after, limit).map(Ok)
    }

    fn shared_keys(
        &mut self,
        namespace: &Namespace,
        prefix: &fsx_domain::data::KeyPrefix,
        after: Option<&DataKey>,
        limit: usize,
    ) -> Result<Result<Vec<fsx_core::identity::SharedKey>, Refusal>, Fault> {
        crate::world_data::keys(&self.conn, namespace, prefix, after, limit).map(Ok)
    }

    fn shared_set(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::data::SetShared,
        now_ms: i64,
    ) -> Result<(Answer, Option<DataEvent>), Fault> {
        crate::world_data::set(self, scope, era, input, now_ms)
    }

    fn playtime_select(&mut self, character: &CharacterId, now_ms: i64) -> Result<(), Fault> {
        if now_ms < 0 {
            return Err(bad("selection time"));
        }
        self.conn.execute_cached(
            "INSERT INTO character_playtime (character_id, playtime_ms, selected_since_ms) \
             VALUES (?1, 0, ?2) ON CONFLICT(character_id) DO UPDATE SET \
             selected_since_ms = COALESCE(character_playtime.selected_since_ms, excluded.selected_since_ms)",
            params![character.as_str(), now_ms],
        ).map_err(integrity)?;
        Ok(())
    }

    fn playtime_release(&mut self, character: &CharacterId, now_ms: i64) -> Result<(), Fault> {
        if now_ms < 0 {
            return Err(bad("release time"));
        }
        let current: Option<(i64, Option<i64>)> = self.conn.query_row_cached(
            "SELECT playtime_ms, selected_since_ms FROM character_playtime WHERE character_id = ?1",
            [character.as_str()], |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional().map_err(integrity)?;
        let Some((played, Some(since))) = current else {
            return Ok(());
        };
        let elapsed = now_ms.saturating_sub(since).max(0);
        let total = played
            .checked_add(elapsed)
            .ok_or_else(|| bad("playtime overflow"))?;
        expect_one(self.conn.execute_cached(
            "UPDATE character_playtime SET playtime_ms = ?1, selected_since_ms = NULL, \
             last_played_at_ms = ?2 WHERE character_id = ?3 AND selected_since_ms = ?4",
            params![total, now_ms, character.as_str(), since],
        ))
    }

    fn set_profile(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &SetProfile,
        now: i64,
    ) -> Result<Answer, Fault> {
        let intent = input.intent();
        let age = self.identity_ext.profile_age;
        let low = self.low_space();
        let tx = match self.begin()? {
            Ok(tx) => tx,
            Err(r) => return Ok(Err(r)),
        };
        if let Some(row) = find(&tx, scope)? {
            if row.status == "cancelled" || row.intent.as_deref() == Some(&intent) {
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
        if scope.actor.kind() != "account" {
            return Err(bad("profile actor"));
        }
        if age
            .check(
                input.profile.birth,
                Date::from_unix_ms(now.saturating_mul(1000)),
            )
            .is_err()
        {
            return Ok(Err(Refusal::new(
                ErrorCode::InvalidArgument,
                "birthDate is outside configured age bounds",
            )));
        }
        let available: bool = tx.query_row_cached(
            "SELECT EXISTS (SELECT 1 FROM characters c WHERE c.character_id = ?1 AND c.account_id = ?2 \
             AND c.status = 'active' AND NOT EXISTS (SELECT 1 FROM character_profiles p WHERE p.character_id = c.character_id))",
            params![input.character.as_str(), scope.actor.id()], |r| r.get(0),
        ).map_err(integrity)?;
        let (status, reason, result) = if available {
            let profile = &input.profile;
            expect_one(tx.execute_cached(
                "INSERT INTO character_profiles (character_id, first_name, last_name, birth_date, gender, nationality, height_cm, set_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![input.character.as_str(), profile.first.as_str(), profile.last.as_str(),
                    profile.birth.to_string(), profile.gender.as_str(),
                    profile.nationality.as_ref().map(|v| v.as_str()), profile.height.map(|h| h.get()), now],
            ))?;
            (
                Status::Committed,
                None,
                Some(serde_json::json!({"characterId": input.character.as_str()}).to_string()),
            )
        } else {
            (Status::Declined, Some(ReceiptReason::StateChanged), None)
        };
        let row = record(
            &tx,
            scope,
            era,
            &Entry {
                command: "character.setProfile",
                version: fsx_domain::profile::SET_PROFILE_VERSION,
                intent: Some(&intent),
                status,
                reason,
                result: result.as_deref(),
                subject: Some(input.character.as_str()),
            },
            now,
        )?;
        commit(tx)?;
        Ok(Ok(receipt(&scope.operation, &row)?))
    }

    fn delete_character(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &DeleteCharacter,
        selected: bool,
        now: i64,
    ) -> Result<Answer, Fault> {
        let intent = input.intent();
        let low = self.low_space();
        let tx = match self.begin()? {
            Ok(tx) => tx,
            Err(r) => return Ok(Err(r)),
        };
        if let Some(row) = find(&tx, scope)? {
            if row.status == "cancelled" || row.intent.as_deref() == Some(&intent) {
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
        if scope.actor.kind() != "account" {
            return Err(bad("deleting actor"));
        }
        let changed = if selected {
            0
        } else {
            tx.execute_cached(
            "UPDATE characters SET status = 'deleted', deleted_at = ?1 WHERE character_id = ?2 AND account_id = ?3 AND status = 'active'",
            params![now, input.character.as_str(), scope.actor.id()],
        ).map_err(integrity)?
        };
        let status = if changed == 1 {
            Status::Committed
        } else {
            Status::Declined
        };
        let reason = if changed == 1 {
            None
        } else {
            Some(ReceiptReason::StateChanged)
        };
        let result = (changed == 1)
            .then(|| serde_json::json!({"characterId": input.character.as_str()}).to_string());
        let row = record(
            &tx,
            scope,
            era,
            &Entry {
                command: "character.delete",
                version: fsx_domain::profile::DELETE_VERSION,
                intent: Some(&intent),
                status,
                reason,
                result: result.as_deref(),
                subject: Some(input.character.as_str()),
            },
            now,
        )?;
        commit(tx)?;
        Ok(Ok(receipt(&scope.operation, &row)?))
    }

    fn create_with_profile(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &CreateCharacter,
        profile: &Profile,
        new_character: &CharacterId,
        now: i64,
    ) -> Result<Answer, Fault> {
        let intent = fsx_domain::profile::create_intent(input, profile);
        let settings = self.identity_ext.clone();
        let number_starts: Vec<u128> = settings
            .numbers
            .iter()
            .map(|_| self.identity_entropy.draw())
            .collect();
        let modules = self.modules;
        let economy = self.economy.clone();
        let low = self.low_space();
        let tx = match self.begin()? {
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
        if settings
            .profile_age
            .check(profile.birth, Date::from_unix_ms(now.saturating_mul(1000)))
            .is_err()
        {
            return Ok(Err(Refusal::new(
                ErrorCode::InvalidArgument,
                "birthDate is outside configured age bounds",
            )));
        }
        if scope.actor.kind() != "account" {
            return Err(bad("creating actor"));
        }
        let account = scope.actor.id();
        let account_exists: bool = tx
            .query_row_cached(
                "SELECT EXISTS (SELECT 1 FROM accounts WHERE account_id = ?1)",
                [account],
                |r| r.get(0),
            )
            .map_err(integrity)?;
        if !account_exists {
            return Err(bad("creating account"));
        }
        if input.slot.get()
            > crate::identity_admin::slot_limit(&tx, account, settings.character_slots)
                .map_err(integrity)?
        {
            return Ok(Err(crate::identity_admin::beyond_slots()));
        }
        let used: Vec<Slot> = {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT slot FROM characters WHERE account_id = ?1 AND status = 'active'",
                )
                .map_err(integrity)?;
            stmt.query_map([account], |r| r.get::<_, u32>(0))
                .map_err(integrity)?
                .map(|r| Slot::new(r.map_err(integrity)?).map_err(|_| bad("slot")))
                .collect::<Result<_, _>>()?
        };
        let row = if let Err(reason) = input.plan(&used) {
            record(
                &tx,
                scope,
                era,
                &Entry {
                    command: "character.create",
                    version: fsx_domain::profile::CREATE_PROFILE_VERSION,
                    intent: Some(&intent),
                    status: Status::Declined,
                    reason: Some(reason),
                    result: None,
                    subject: Some(account),
                },
                now,
            )?
        } else {
            expect_one(tx.execute_cached(
                "INSERT INTO characters (character_id, account_id, slot, display_name, status, created_at) \
                 VALUES (?1, ?2, ?3, ?4, 'active', ?5)",
                params![new_character.as_str(), account, input.slot.get(), input.display_name.as_str(), now],
            ))?;
            crate::modules::on_character_created(
                &tx,
                &modules,
                economy.as_ref(),
                new_character,
                now,
            )?;
            if let Err(refusal) = initialize(
                &tx,
                &settings,
                &number_starts,
                new_character,
                Some(profile),
                now,
            )? {
                return Ok(Err(refusal));
            }
            let starter_items = match plan_starter_grant(
                &tx,
                &settings,
                &modules,
                economy.as_ref(),
                new_character,
            )? {
                Ok(p) => p,
                Err(r) => return Ok(Err(r)),
            };
            let result = serde_json::json!({"characterId": new_character.as_str(), "slot": input.slot.get()}).to_string();
            let row = record(
                &tx,
                scope,
                era,
                &Entry {
                    command: "character.create",
                    version: fsx_domain::profile::CREATE_PROFILE_VERSION,
                    intent: Some(&intent),
                    status: Status::Committed,
                    reason: None,
                    result: Some(&result),
                    subject: Some(new_character.as_str()),
                },
                now,
            )?;
            apply_starter_grant(
                &tx,
                &settings,
                economy.as_ref(),
                new_character,
                starter_items,
                row.key_id,
                now,
            )?;
            row
        };
        commit(tx)?;
        Ok(Ok(receipt(&scope.operation, &row)?))
    }

    fn profile_details(&mut self, character: &CharacterId) -> Result<ProfileDetails, Fault> {
        let profile = stored_profile(&self.conn, character)?;
        let numbers = stored_numbers(&self.conn, character)?;
        let played: Option<(i64, Option<i64>)> = self.conn.query_row_cached(
            "SELECT playtime_ms, last_played_at_ms FROM character_playtime WHERE character_id = ?1",
            [character.as_str()], |r| Ok((r.get(0)?, r.get(1)?))
        ).optional().map_err(integrity)?;
        let (playtime_seconds, last_played_at_ms) = match played {
            Some((ms, at)) => (u64::try_from(ms).map_err(|_| bad("playtime"))? / 1000, at),
            None => (0, None),
        };
        Ok(ProfileDetails {
            profile,
            numbers,
            playtime_seconds,
            last_played_at_ms,
        })
    }

    fn active_character(&mut self, character: &CharacterId) -> Result<bool, Fault> {
        self.conn.query_row_cached(
            "SELECT EXISTS (SELECT 1 FROM characters WHERE character_id = ?1 AND status = 'active')",
            [character.as_str()], |r| r.get(0)
        ).map_err(integrity)
    }

    fn lookup(&mut self, query: &Lookup) -> Result<Result<Option<LookupView>, Refusal>, Fault> {
        let row: Option<(String, String)> = match query {
            Lookup::Character(id) => self.conn.query_row_cached(
                "SELECT character_id, display_name FROM characters WHERE character_id = ?1 AND status = 'active'",
                [id.as_str()], |r| Ok((r.get(0)?, r.get(1)?))
            ).optional().map_err(integrity)?,
            Lookup::Number { kind, value } => self.conn.query_row_cached(
                "SELECT c.character_id, c.display_name FROM character_numbers n \
                 JOIN characters c ON c.character_id = n.character_id \
                 WHERE n.kind = ?1 AND n.value = ?2 AND c.status = 'active'",
                params![kind.as_str(), value.as_str()], |r| Ok((r.get(0)?, r.get(1)?))
            ).optional().map_err(integrity)?,
        };
        row.map(|(id, name)| {
            let character = CharacterId::parse(&id).map_err(|_| bad("character ID"))?;
            Ok(LookupView {
                numbers: stored_numbers(&self.conn, &character)?,
                character,
                display_name: DisplayName::parse(&name).map_err(|_| bad("display name"))?,
            })
        })
        .transpose()
        .map(Ok)
    }

    fn ban(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &Ban,
        ban: &BanId,
        now_ms: i64,
    ) -> Result<Answer, Fault> {
        moderation::ban(self, scope, era, input, ban, now_ms)
    }

    fn unban(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &Unban,
        now_ms: i64,
    ) -> Result<Answer, Fault> {
        moderation::unban(self, scope, era, input, now_ms)
    }

    fn bans_page(
        &mut self,
        filter: BanFilter,
        after: Option<(i64, &BanId)>,
        limit: usize,
        now_ms: i64,
    ) -> Result<Result<Vec<BanView>, Refusal>, Fault> {
        moderation::bans_page(&self.conn, filter, after, limit, now_ms)
    }

    fn moderation_check(
        &mut self,
        identifiers: &[StaffIdentifier],
        now_ms: i64,
    ) -> Result<Result<CheckView, Refusal>, Fault> {
        moderation::check(&self.conn, &self.identity_ext.staff, identifiers, now_ms)
    }
}
