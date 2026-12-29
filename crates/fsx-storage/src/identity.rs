// SPDX-License-Identifier: GPL-3.0-only
//! The SQLite implementation of the core storage interface for identity and
//! receipts. Each durable command is one `BEGIN IMMEDIATE` transaction that
//! follows the ordered operation algorithm.

use crate::cached::Cached;
use crate::tx::Transaction;
use fsx_core::outcome::{Answer, Fault, Receipt, Refusal, Status};
use fsx_core::storage::{CharacterSummary, Scope, Storage};
use fsx_domain::identity::{CREATE_VERSION, CreateCharacter, DisplayName, Identifier, Slot};
use fsx_types::{AccountId, CharacterId, EraId, ErrorCode, OperationId, ReceiptReason};
use rusqlite::{Connection, OptionalExtension, params};

pub(crate) use crate::fault::integrity;
use crate::fault::{classify, commit_fault};
pub(crate) use crate::receipts::{
    Entry, Key, Row, find, find_key, next_sequence, outside_era, receipt, record, record_key,
    record_key_by,
};

/// The executor's storage: owns the world's only write connection.
#[derive(Debug)]
pub struct SqliteStorage {
    /// Whether commands run inside a group of commits.
    group: crate::tx::Group,
    /// When the disk last had room far beyond its reserve.
    roomy: std::cell::Cell<Option<std::time::Instant>>,
    pub(crate) conn: Connection,
    /// Enabled gameplay modules, as validated by the server config.
    pub(crate) modules: crate::modules::Enabled,
    /// The economy settings when the module is enabled.
    pub(crate) economy: Option<crate::economy::Settings>,
    /// Identity policy and the number allocator for this world.
    pub(crate) identity_ext: crate::identity_ext::Settings,
    pub(crate) identity_entropy: crate::identity_ext::Entropy,
    /// Licences and token matching.
    pub(crate) identity_admin: crate::identity_admin::Settings,
    /// The world's keys, read once.
    pub(crate) world_keys: Option<crate::identity_admin::Keys>,
    /// The payroll interval this process last ran or found run, so later
    /// ticks in it read nothing.
    pub(crate) payroll_considered: Option<i64>,
    /// `money.payAny` payments into group accounts within the budget
    /// window, read from the ledger once.
    pub(crate) group_pays: Option<crate::money::budget::GroupPays>,
    /// `[inventory.drops]`, when configured.
    pub(crate) drops: Option<fsx_domain::containers::DropSettings>,
    /// `[items.<id>.use]` by item: what `inventory.use` removes and changes.
    uses: std::collections::BTreeMap<fsx_domain::inventory::ItemId, fsx_domain::status::ItemUse>,
    /// `[vehicles]` when the vehicles module is enabled.
    vehicles: Option<fsx_domain::vehicles::VehicleSettings>,
    /// `[economy.joint_accounts]`.
    pub(crate) joint: fsx_domain::joint::JointSettings,
    /// `storage.reserve_mib`: new durable writes stop above it.
    reserve: Option<crate::reserve::Reserve>,
}

/// Prepared statements kept per connection: above the number of distinct
/// cached statements (about 300, a few KiB each).
const STATEMENT_CACHE: usize = 512;

impl SqliteStorage {
    /// Wrap a connection opened with [`crate::open`] on a verified world.
    pub fn new(conn: Connection) -> SqliteStorage {
        // Room for every statement the hot paths cache, so one command's
        // statements do not evict another's. Bounded.
        conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
        SqliteStorage {
            group: crate::tx::Group::default(),
            roomy: std::cell::Cell::new(None),
            conn,
            modules: crate::modules::Enabled::default(),
            economy: None,
            identity_ext: crate::identity_ext::Settings::default(),
            identity_entropy: crate::identity_ext::Entropy::system(),
            identity_admin: crate::identity_admin::Settings::default(),
            world_keys: None,
            payroll_considered: None,
            group_pays: None,
            drops: None,
            uses: std::collections::BTreeMap::new(),
            vehicles: None,
            joint: fsx_domain::joint::JointSettings::default(),
            reserve: None,
        }
    }

    /// Refuse new durable writes when free space on the world's volume is
    /// below `reserve` (`crate::reserve`).
    pub fn set_reserve(&mut self, reserve: crate::reserve::Reserve) {
        self.reserve = Some(reserve);
    }

    /// The refusal for a new durable outcome, measured before its
    /// transaction begins and applied after its stored outcome is ruled
    /// out, so duplicates are still answered.
    pub(crate) fn low_space(&self) -> Option<Refusal> {
        let reserve = self.reserve.as_ref()?;
        if (self.roomy.get()).is_some_and(|at| at.elapsed() < crate::reserve::RECHECK) {
            return None;
        }
        let (refusal, roomy) = reserve.look();
        self.roomy.set(roomy.then(std::time::Instant::now));
        refusal
    }

    /// Declare the enabled modules (identity is always on).
    pub fn with_modules(mut self, modules: crate::modules::Enabled) -> SqliteStorage {
        self.modules = modules;
        self
    }

    /// Enable the economy module with its configured currency and floor.
    pub fn with_economy(mut self, settings: crate::economy::Settings) -> SqliteStorage {
        self.modules.economy = true;
        self.economy = Some(settings);
        self
    }

    /// Licences and token matching.
    pub fn with_identity_admin(
        mut self,
        settings: crate::identity_admin::Settings,
    ) -> SqliteStorage {
        self.identity_admin = settings;
        self
    }

    pub fn with_identity_extensions(
        mut self,
        settings: crate::identity_ext::Settings,
    ) -> SqliteStorage {
        self.identity_ext = settings;
        self
    }

    pub(crate) fn economy(&self) -> Option<crate::economy::Settings> {
        self.economy.clone()
    }

    /// Allow ground drops with these settings (`[inventory.drops]`).
    pub fn with_drops(mut self, settings: fsx_domain::containers::DropSettings) -> SqliteStorage {
        self.drops = Some(settings);
        self
    }

    pub(crate) fn drops(&self) -> Option<fsx_domain::containers::DropSettings> {
        self.drops
    }

    /// `clear_on_restart`: close every open drop, each with its recorded
    /// removals, before the executor accepts calls. Returns how many closed.
    pub fn clear_drops(&mut self, era: &EraId, now: i64) -> Result<usize, Fault> {
        crate::inventory::drops::clear(self, era, now)
    }

    /// Without `clear_on_restart`: open drops take the configured lifetime
    /// from their last change. Returns how many expiries changed.
    pub fn rederive_drop_expiry(
        &mut self,
        lifetime_minutes: u32,
        now: i64,
    ) -> Result<usize, Fault> {
        crate::inventory::drops::rederive(&self.conn, lifetime_minutes, now)
    }

    /// The configured item uses (`[items.<id>.use]`). An item without one
    /// can't be used.
    pub fn with_item_uses(
        mut self,
        uses: std::collections::BTreeMap<
            fsx_domain::inventory::ItemId,
            fsx_domain::status::ItemUse,
        >,
    ) -> SqliteStorage {
        self.uses = uses;
        self
    }

    /// The use of `item`, if it has one.
    pub(crate) fn item_use(
        &self,
        item: &fsx_domain::inventory::ItemId,
    ) -> Option<fsx_domain::status::ItemUse> {
        self.uses.get(item).cloned()
    }

    /// The joint account limits (`[economy.joint_accounts]`).
    pub fn with_joint(mut self, settings: fsx_domain::joint::JointSettings) -> SqliteStorage {
        self.joint = settings;
        self
    }

    /// Enable the vehicles module with its settings (`[vehicles]`).
    pub fn with_vehicles(
        mut self,
        settings: fsx_domain::vehicles::VehicleSettings,
    ) -> SqliteStorage {
        self.modules.vehicles = true;
        self.vehicles = Some(settings);
        self
    }

    pub(crate) fn vehicles(&self) -> Option<&fsx_domain::vehicles::VehicleSettings> {
        self.vehicles.as_ref()
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// The enabled gameplay modules.
    pub(crate) fn modules(&self) -> crate::modules::Enabled {
        self.modules
    }

    pub(crate) fn begin(&mut self) -> Result<Result<Transaction<'_>, Refusal>, Fault> {
        match self.group.transaction(&mut self.conn) {
            Ok(tx) => Ok(Ok(tx)),
            Err(e) if crate::tx::is_busy(&e) => Ok(Err(Refusal::new(
                ErrorCode::Unavailable,
                "storage busy; nothing was executed",
            ))),
            Err(e) => Err(classify(e, Fault::Integrity)),
        }
    }
}

pub(crate) fn expect_one(changed: rusqlite::Result<usize>) -> Result<(), Fault> {
    match changed.map_err(integrity)? {
        1 => Ok(()),
        n => Err(Fault::Integrity(format!("guarded write changed {n} rows"))),
    }
}

/// Commit once. A failure leaves the outcome unknown.
pub(crate) fn commit(tx: Transaction<'_>) -> Result<(), Fault> {
    tx.commit().map_err(commit_fault)
}

fn account_exists(conn: &Connection, account: &str) -> Result<bool, Fault> {
    conn.query_row_cached(
        "SELECT count(*) FROM accounts WHERE account_id = ?1",
        [account],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n == 1)
    .map_err(integrity)
}

impl Storage for SqliteStorage {
    fn group_begin(&mut self) -> Result<bool, Fault> {
        self.group.begin(&self.conn)
    }

    fn group_end(&mut self) -> Result<(), Fault> {
        self.group.end(&self.conn)
    }

    fn bind_account(
        &mut self,
        identifier: &Identifier,
        new_account: &AccountId,
        now: i64,
    ) -> Result<Result<(AccountId, bool), Refusal>, Fault> {
        let low = self.low_space();
        let tx = match self.begin()? {
            Ok(tx) => tx,
            Err(r) => return Ok(Err(r)),
        };
        let existing: Option<String> = tx
            .query_row_cached(
                "SELECT account_id FROM account_identifiers WHERE provider = ?1 AND identifier = ?2",
                params![identifier.provider(), identifier.value()],
                |r| r.get(0),
            )
            .optional()
            .map_err(integrity)?;
        if let Some(id) = existing {
            let account = AccountId::parse(&id)
                .map_err(|_| Fault::Integrity("stored account ID is invalid".into()))?;
            return Ok(Ok((account, false)));
        }
        if let Some(r) = low {
            return Ok(Err(r));
        }
        expect_one(tx.execute_cached(
            "INSERT INTO accounts (account_id, created_at) VALUES (?1, ?2)",
            params![new_account.as_str(), now],
        ))?;
        expect_one(tx.execute_cached(
            "INSERT INTO account_identifiers (provider, identifier, account_id, bound_at) VALUES (?1, ?2, ?3, ?4)",
            params![identifier.provider(), identifier.value(), new_account.as_str(), now],
        ))?;
        expect_one(tx.execute_cached(
            "INSERT INTO audit_events (sequence, action, subject, at) VALUES (NULL, 'account.created', ?1, ?2)",
            params![new_account.as_str(), now],
        ))?;
        // Fault points cover durable operations only, not binding.
        commit(tx)?;
        Ok(Ok((new_account.clone(), true)))
    }

    fn characters(&mut self, account: &AccountId) -> Result<Vec<CharacterSummary>, Fault> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT character_id, slot, display_name FROM characters \
                 WHERE account_id = ?1 AND status = 'active' ORDER BY slot",
            )
            .map_err(integrity)?;
        let rows = stmt
            .query_map([account.as_str()], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, u32>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(integrity)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(integrity)?;
        rows.into_iter()
            .map(|(id, slot, name)| {
                let bad = || Fault::Integrity("stored character is invalid".into());
                Ok(CharacterSummary {
                    id: CharacterId::parse(&id).map_err(|_| bad())?,
                    slot: Slot::new(slot).map_err(|_| bad())?,
                    display_name: DisplayName::parse(&name).map_err(|_| bad())?,
                })
            })
            .collect()
    }

    fn character(
        &mut self,
        account: &AccountId,
        character: &CharacterId,
    ) -> Result<Option<CharacterSummary>, Fault> {
        let row: Option<(u32, String)> = self
            .conn
            .query_row_cached(
                "SELECT slot, display_name FROM characters \
                 WHERE character_id = ?1 AND account_id = ?2 AND status = 'active'",
                params![character.as_str(), account.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(integrity)?;
        let Some((slot, name)) = row else {
            return Ok(None);
        };
        let bad = || Fault::Integrity("stored character is invalid".into());
        Ok(Some(CharacterSummary {
            id: character.clone(),
            slot: Slot::new(slot).map_err(|_| bad())?,
            display_name: DisplayName::parse(&name).map_err(|_| bad())?,
        }))
    }

    fn create_character(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &CreateCharacter,
        new_character: &CharacterId,
        now: i64,
    ) -> Result<Answer, Fault> {
        let intent = input.intent();
        let modules = self.modules;
        let economy = self.economy.clone();
        let identity_ext = self.identity_ext.clone();
        let number_starts: Vec<u128> = identity_ext
            .numbers
            .iter()
            .map(|_| self.identity_entropy.draw())
            .collect();
        let low = self.low_space();
        let everyone = self.identity_ext.character_slots;
        let tx = match self.begin()? {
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
        if identity_ext.profile_required {
            return Ok(Err(Refusal::new(
                ErrorCode::InvalidArgument,
                "a profile is required to create a character",
            )));
        }
        let account = scope.actor.id();
        if scope.actor.kind() != "account" || !account_exists(&tx, account)? {
            return Err(Fault::Integrity(
                "character.create without a bound account".into(),
            ));
        }
        if input.slot.get()
            > crate::identity_admin::slot_limit(&tx, account, everyone).map_err(integrity)?
        {
            return Ok(Err(crate::identity_admin::beyond_slots()));
        }
        let used: Vec<Slot> = {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT slot FROM characters WHERE account_id = ?1 AND status = 'active'",
                )
                .map_err(integrity)?;
            let slots = stmt
                .query_map([account], |r| r.get::<_, u32>(0))
                .map_err(integrity)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(integrity)?;
            slots
                .into_iter()
                .map(|s| {
                    Slot::new(s).map_err(|_| Fault::Integrity("stored slot is invalid".into()))
                })
                .collect::<Result<_, _>>()?
        };
        let row = match input.plan(&used) {
            Err(reason) => record(
                &tx,
                scope,
                era,
                &Entry {
                    command: "character.create",
                    version: CREATE_VERSION,
                    intent: Some(&intent),
                    status: Status::Declined,
                    reason: Some(reason),
                    result: None,
                    subject: Some(account),
                },
                now,
            )?,
            Ok(()) => {
                expect_one(tx.execute_cached(
                    "INSERT INTO characters (character_id, account_id, slot, display_name, status, created_at) \
                     VALUES (?1, ?2, ?3, ?4, 'active', ?5)",
                    params![
                        new_character.as_str(),
                        account,
                        input.slot.get(),
                        input.display_name.as_str(),
                        now
                    ],
                ))?;
                // Create the zero wallet and empty bag for enabled modules in
                // the same transaction.
                crate::modules::on_character_created(
                    &tx,
                    &modules,
                    economy.as_ref(),
                    new_character,
                    now,
                )?;
                if let Err(refusal) = crate::identity_ext::initialize(
                    &tx,
                    &identity_ext,
                    &number_starts,
                    new_character,
                    None,
                    now,
                )? {
                    return Ok(Err(refusal));
                }
                let starter_items = match crate::identity_ext::plan_starter_grant(
                    &tx,
                    &identity_ext,
                    &modules,
                    economy.as_ref(),
                    new_character,
                )? {
                    Ok(p) => p,
                    Err(r) => return Ok(Err(r)),
                };
                let result = serde_json::json!({
                    "characterId": new_character.as_str(),
                    "slot": input.slot.get(),
                })
                .to_string();
                let row = record(
                    &tx,
                    scope,
                    era,
                    &Entry {
                        command: "character.create",
                        version: CREATE_VERSION,
                        intent: Some(&intent),
                        status: Status::Committed,
                        reason: None,
                        result: Some(&result),
                        subject: Some(new_character.as_str()),
                    },
                    now,
                )?;
                crate::identity_ext::apply_starter_grant(
                    &tx,
                    &identity_ext,
                    economy.as_ref(),
                    new_character,
                    starter_items,
                    row.key_id,
                    now,
                )?;
                row
            }
        };
        commit(tx)?;
        Ok(Ok(receipt(&scope.operation, &row)?))
    }

    fn get(&mut self, scope: &Scope, era: &EraId) -> Result<Answer, Fault> {
        if let Some(row) = find(&self.conn, scope)? {
            return Ok(Ok(receipt(&scope.operation, &row)?));
        }
        if scope.operation.era() != *era {
            return Ok(Err(outside_era()));
        }
        Ok(Err(Refusal::new(
            ErrorCode::NoReceipt,
            "no receipt for this operation",
        )))
    }

    fn recent(
        &mut self,
        actor: &fsx_core::storage::Actor,
        resource: &fsx_types::ResourceName,
        before: Option<u64>,
        limit: u32,
    ) -> Result<Vec<Receipt>, Fault> {
        let before = before.map_or(i64::MAX, |b| i64::try_from(b).unwrap_or(i64::MAX));
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT k.operation_id, r.status, r.intent, r.reason, r.result, r.sequence, k.key_id \
                 FROM operation_keys k JOIN operation_receipts r ON r.key_id = k.key_id \
                 WHERE k.actor_kind = ?1 AND k.actor_id = ?2 AND k.resource = ?3 AND r.sequence < ?4 \
                 AND r.pruned_at IS NULL ORDER BY r.sequence DESC LIMIT ?5",
            )
            .map_err(integrity)?;
        let rows = stmt
            .query_map(
                params![actor.kind(), actor.id(), resource.as_str(), before, limit],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        Row {
                            status: r.get(1)?,
                            intent: r.get(2)?,
                            reason: r.get(3)?,
                            result: r.get(4)?,
                            sequence: r.get(5)?,
                            key_id: r.get(6)?,
                        },
                    ))
                },
            )
            .map_err(integrity)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(integrity)?;
        rows.into_iter()
            .map(|(op, row)| {
                let op = OperationId::parse(&op)
                    .map_err(|_| Fault::Integrity("stored operation ID is invalid".into()))?;
                receipt(&op, &row)
            })
            .collect()
    }

    fn resolve(&mut self, scope: &Scope, era: &EraId, now: i64) -> Result<Answer, Fault> {
        let low = self.low_space();
        let tx = match self.begin()? {
            Ok(tx) => tx,
            Err(r) => return Ok(Err(r)),
        };
        if let Some(row) = find(&tx, scope)? {
            return Ok(Ok(receipt(&scope.operation, &row)?));
        }
        if scope.operation.era() != *era {
            return Ok(Err(outside_era()));
        }
        if let Some(r) = low {
            return Ok(Err(r));
        }
        let row = record(
            &tx,
            scope,
            era,
            &Entry {
                command: "operation.resolve",
                version: "1.0",
                intent: None,
                status: Status::Cancelled,
                reason: Some(ReceiptReason::Cancelled),
                result: None,
                subject: Some(scope.actor.id()),
            },
            now,
        )?;
        commit(tx)?;
        Ok(Ok(receipt(&scope.operation, &row)?))
    }

    fn transfer(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::economy::Transfer,
        now: i64,
    ) -> Result<Answer, Fault> {
        crate::economy::transfer(self, scope, era, input, now)
    }

    fn balance(
        &mut self,
        character: &CharacterId,
    ) -> Result<Result<fsx_domain::economy::WalletState, Refusal>, Fault> {
        crate::economy::balance(self, character)
    }

    fn group_state(
        &mut self,
        character: &CharacterId,
    ) -> Result<Result<fsx_core::storage::GroupState, Refusal>, Fault> {
        crate::groups::state(self, character.as_str())
    }

    fn assign_group(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::groups::AssignGroup,
        now: i64,
    ) -> Result<Answer, Fault> {
        crate::groups::assign(self, scope, era, input, now)
    }

    fn remove_group(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::groups::RemoveGroup,
        now: i64,
    ) -> Result<Answer, Fault> {
        crate::groups::remove(self, scope, era, input, now)
    }

    fn set_primary_group(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::groups::SetPrimary,
        now: i64,
    ) -> Result<Answer, Fault> {
        crate::groups::set_primary(self, scope, era, input, now)
    }

    fn manage_group_any(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::groups::ManageAny,
        now: i64,
    ) -> Result<Answer, Fault> {
        crate::groups_ext::manage_any(self, scope, era, input, now)
    }

    fn group_members(
        &mut self,
        query: fsx_core::storage::MemberQuery<'_>,
    ) -> Result<Result<fsx_core::storage::MemberRows, Refusal>, Fault> {
        crate::groups_ext::members(self, query)
    }

    /// Configured group types are seeded with the policy: their rows say
    /// whether the view carries `primaries`.
    fn projects_primaries(&self) -> bool {
        self.modules.groups
            && self
                .conn
                .query_row_cached("SELECT EXISTS (SELECT 1 FROM group_types)", [], |r| {
                    r.get::<_, bool>(0)
                })
                .unwrap_or(false)
    }

    fn inventory_page(
        &mut self,
        character: &CharacterId,
        after: u32,
        limit: u32,
    ) -> Result<Result<fsx_core::storage::BagPage, Refusal>, Fault> {
        crate::inventory::page(self, character, after, limit)
    }

    fn bag_summary(
        &mut self,
        character: &CharacterId,
    ) -> Result<Result<fsx_core::storage::BagSummary, Refusal>, Fault> {
        crate::inventory::summary(self, character)
    }

    fn inventory_move(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::inventory::MoveStack,
        now: i64,
    ) -> Result<Answer, Fault> {
        crate::inventory::apply_move(self, scope, era, input, now)
    }

    fn use_item(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::status::UseItem,
        now_ms: i64,
    ) -> Result<Answer, Fault> {
        crate::status::apply_use(self, scope, era, input, now_ms)
    }

    fn adjust_status(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::status::AdjustStatus,
        now_ms: i64,
    ) -> Result<Answer, Fault> {
        crate::status::adjust(self, scope, era, input, now_ms)
    }

    fn status_values(
        &mut self,
        character: &CharacterId,
    ) -> Result<Result<Vec<fsx_core::storage::StatusValue>, Refusal>, Fault> {
        crate::status::values(self, character)
    }

    fn status_select(&mut self, character: &CharacterId, now_ms: i64) -> Result<(), Fault> {
        crate::status::select(self, character, now_ms)
    }

    fn status_release(&mut self, character: &CharacterId, now_ms: i64) -> Result<(), Fault> {
        crate::status::release(self, character, now_ms)
    }

    fn shop_offer(
        &mut self,
        offer: &fsx_domain::shop::OfferId,
    ) -> Result<Result<Option<fsx_domain::shop::Terms>, Refusal>, Fault> {
        crate::shop::offer(self, offer)
    }

    fn purchase(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::shop::Purchase,
        duty: Option<&fsx_domain::groups::GroupId>,
        now: i64,
    ) -> Result<Answer, Fault> {
        crate::shop::purchase(self, scope, era, input, duty, now)
    }

    fn container_page(
        &mut self,
        character: &CharacterId,
        container: &fsx_domain::containers::ContainerRef,
        duty: Option<&fsx_domain::groups::GroupId>,
        after: u32,
        limit: u32,
        now: i64,
    ) -> Result<Result<fsx_core::containers::ContainerPage, Refusal>, Fault> {
        if !self.modules.inventory {
            return Ok(Err(Refusal::new(
                ErrorCode::Unsupported,
                "inventory is not enabled",
            )));
        }
        crate::inventory::containers::page(
            &self.conn,
            character,
            container,
            duty,
            self.vehicles.as_ref(),
            after,
            limit,
            now,
        )
    }

    fn inventory_transfer(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::containers::TransferStack,
        duty: Option<&fsx_domain::groups::GroupId>,
        now: i64,
    ) -> Result<(Answer, Vec<fsx_core::containers::ContainerEvent>), Fault> {
        crate::inventory::apply_transfer(self, scope, era, input, duty, now)
    }

    fn inventory_drop(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::containers::DropStack,
        drop: &fsx_domain::containers::DropId,
        now: i64,
    ) -> Result<(Answer, Vec<fsx_core::containers::ContainerEvent>), Fault> {
        crate::inventory::apply_drop(self, scope, era, input, drop, now)
    }

    fn inventory_give(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::containers::GiveStack,
        live: bool,
        now: i64,
    ) -> Result<Answer, Fault> {
        crate::inventory::apply_give(self, scope, era, input, live, now)
    }

    fn drops_page(
        &mut self,
        after: Option<&fsx_domain::containers::DropId>,
        limit: u32,
        now: i64,
    ) -> Result<Result<Vec<fsx_core::containers::DropView>, Refusal>, Fault> {
        if !self.modules.inventory {
            return Ok(Err(Refusal::new(
                ErrorCode::Unsupported,
                "inventory is not enabled",
            )));
        }
        Ok(Ok(crate::inventory::containers::drops(
            &self.conn, after, limit, now,
        )?))
    }

    fn expire_drops(
        &mut self,
        era: &EraId,
        now: i64,
        only: Option<&fsx_domain::containers::DropId>,
        limit: u32,
    ) -> Result<Vec<fsx_core::containers::ContainerEvent>, Fault> {
        crate::inventory::drops::expire(self, era, now, only, limit)
    }

    fn items_left(
        &mut self,
        resource: &fsx_types::ResourceName,
        item: &fsx_domain::inventory::ItemId,
        budget: u32,
        now: i64,
    ) -> Result<u32, Fault> {
        crate::inventory::grants::left(&self.conn, resource, item, budget, now)
    }

    fn items_spent(
        &mut self,
        resource: &fsx_types::ResourceName,
        now: i64,
    ) -> Result<std::collections::BTreeMap<String, u64>, Fault> {
        crate::inventory::grants::spent_items(&self.conn, resource, now)
    }

    fn grant_items(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::items::GrantItems,
        budget: u32,
        now: i64,
    ) -> Result<Answer, Fault> {
        crate::inventory::grants::apply_grant(self, scope, era, input, budget, now)
    }

    fn take_items(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::items::TakeItems,
        now: i64,
    ) -> Result<Answer, Fault> {
        crate::inventory::grants::apply_take(self, scope, era, input, now)
    }

    fn set_metadata(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::items::SetMetadata,
        now: i64,
    ) -> Result<Answer, Fault> {
        crate::inventory::grants::apply_set_metadata(self, scope, era, input, now)
    }

    fn vehicles_page(
        &mut self,
        character: &CharacterId,
        after: Option<&fsx_domain::vehicles::VehicleId>,
        limit: u32,
    ) -> Result<Result<Vec<fsx_domain::vehicles::Vehicle>, Refusal>, Fault> {
        if self.vehicles.is_none() {
            return Ok(Err(Refusal::new(
                ErrorCode::Unsupported,
                "vehicles are not enabled",
            )));
        }
        Ok(Ok(crate::vehicles::page(
            &self.conn, character, after, limit,
        )?))
    }

    fn vehicle(
        &mut self,
        by: &fsx_core::vehicles::VehicleLookup,
    ) -> Result<Result<Option<fsx_domain::vehicles::Vehicle>, Refusal>, Fault> {
        if self.vehicles.is_none() {
            return Ok(Err(Refusal::new(
                ErrorCode::Unsupported,
                "vehicles are not enabled",
            )));
        }
        Ok(Ok(crate::vehicles::lookup(&self.conn, by)?))
    }

    fn register_vehicle(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::vehicles::RegisterVehicle,
        budget: fsx_domain::vehicles_ext::RegisterBudget,
        now: i64,
    ) -> Result<(Answer, Vec<fsx_core::vehicles::VehicleEvent>), Fault> {
        crate::vehicle_register::register(self, scope, era, input, budget, now)
    }

    fn register_vehicle_any(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::vehicles_ext::RegisterAny,
        budget: fsx_domain::vehicles_ext::RegisterBudget,
        now: i64,
    ) -> Result<(Answer, Vec<fsx_core::vehicles::VehicleEvent>), Fault> {
        crate::vehicle_register::register_any(self, scope, era, input, budget, now)
    }

    fn change_vehicle(
        &mut self,
        scope: &Scope,
        era: &EraId,
        change: &fsx_core::storage::VehicleChange,
        store_any: bool,
        now: i64,
    ) -> Result<(Answer, Vec<fsx_core::vehicles::VehicleEvent>), Fault> {
        crate::vehicles::change(self, scope, era, change, store_any, now)
    }

    fn accounts(
        &mut self,
        character: &CharacterId,
    ) -> Result<Result<Vec<(fsx_domain::money::AccountKind, i64)>, Refusal>, Fault> {
        crate::money::ops::accounts(self, character)
    }

    fn money_call(
        &mut self,
        scope: &Scope,
        era: &EraId,
        call: &fsx_core::money::MoneyCall,
        now: i64,
    ) -> Result<fsx_core::money::MoneyOutcome, Fault> {
        crate::money::call(self, scope, era, call, now)
    }

    fn money_history(
        &mut self,
        character: &CharacterId,
        kind: Option<&fsx_domain::money::AccountKind>,
        before: Option<(u64, u32)>,
        limit: u32,
    ) -> Result<Result<Vec<fsx_core::money::HistoryEntry>, Refusal>, Fault> {
        crate::money::history::page(self, character, kind, before, limit)
    }

    fn group_balance(
        &mut self,
        character: &CharacterId,
        group: &fsx_domain::groups::GroupId,
    ) -> Result<Result<(i64, fsx_domain::economy::Currency), Refusal>, Fault> {
        crate::money::ops::group_balance(self, character, group)
    }

    fn holder_balances(
        &mut self,
        holder: &fsx_domain::money_any::MoneyHolder,
    ) -> Result<Result<fsx_core::money::HolderBalances, Refusal>, Fault> {
        crate::money::any::balances(self, holder)
    }

    fn invoices(
        &mut self,
        character: &CharacterId,
        role: fsx_core::money::InvoiceRole,
        before: Option<u64>,
        limit: u32,
    ) -> Result<Result<Vec<fsx_core::money::InvoiceView>, Refusal>, Fault> {
        crate::money::invoices::list(self, character, role, before, limit)
    }

    fn run_payroll(
        &mut self,
        era: &EraId,
        interval_start_ms: i64,
        candidates: &[fsx_core::money::PayrollCandidate],
        now: i64,
    ) -> Result<fsx_core::money::PayrollOutcome, Fault> {
        crate::money::payroll::run(self, era, interval_start_ms, candidates, now)
    }

    fn payroll_settings(&self) -> Option<fsx_domain::money::PayrollSettings> {
        self.economy.as_ref().and_then(|s| s.money.payroll)
    }

    fn take_item(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::items_ext::TakeItem,
        now: i64,
    ) -> Result<Answer, Fault> {
        crate::inventory::capacity::apply_take_item(self, scope, era, input, now)
    }

    fn set_bag_limit(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::items_ext::SetBagLimit,
        now: i64,
    ) -> Result<Answer, Fault> {
        crate::inventory::capacity::apply_bag_limit(self, scope, era, input, now)
    }

    fn define_stash(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::stashes::DefineStash,
        limit: u32,
        now: i64,
    ) -> Result<Answer, Fault> {
        crate::inventory::runtime::define(self, scope, era, input, limit, now)
    }

    fn remove_stash(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::stashes::RemoveStash,
        now: i64,
    ) -> Result<Answer, Fault> {
        crate::inventory::runtime::remove(self, scope, era, input, now)
    }

    fn resource_container_page(
        &mut self,
        resource: &fsx_types::ResourceName,
        container: &fsx_domain::containers::ContainerRef,
        after: u32,
        limit: u32,
        now: i64,
    ) -> Result<Result<fsx_core::containers::ContainerPage, Refusal>, Fault> {
        if !self.modules.inventory {
            return Ok(Err(Refusal::new(
                ErrorCode::Unsupported,
                "inventory is not enabled",
            )));
        }
        crate::inventory::container_items::page(
            &self.conn,
            resource.as_str(),
            container,
            self.vehicles.as_ref(),
            after,
            limit,
            now,
        )
    }

    fn grant_to_container(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::container_items::GrantTo,
        budget: u32,
        now: i64,
    ) -> Result<(Answer, Vec<fsx_core::containers::ContainerEvent>), Fault> {
        crate::inventory::container_items::apply_grant_to(self, scope, era, input, budget, now)
    }

    fn take_from_container(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::container_items::TakeFrom,
        now: i64,
    ) -> Result<(Answer, Vec<fsx_core::containers::ContainerEvent>), Fault> {
        crate::inventory::container_items::apply_take_from(self, scope, era, input, now)
    }

    fn runtime_stash_owner(
        &mut self,
        stash: &fsx_domain::containers::StashId,
    ) -> Result<Option<String>, Fault> {
        crate::inventory::runtime::owner(&self.conn, stash)
    }

    fn vehicles_by(
        &mut self,
        query: &fsx_core::vehicles::VehicleQuery,
        after: Option<&fsx_domain::vehicles::VehicleId>,
        limit: u32,
    ) -> Result<Result<Vec<fsx_domain::vehicles::Vehicle>, Refusal>, Fault> {
        if self.vehicles.is_none() {
            return Ok(Err(Refusal::new(
                ErrorCode::Unsupported,
                "vehicles are not enabled",
            )));
        }
        Ok(Ok(crate::vehicles_ext::page(
            &self.conn, query, after, limit,
        )?))
    }

    fn set_payroll(
        &mut self,
        scope: &Scope,
        era: &EraId,
        input: &fsx_domain::joint::SetPayroll,
        now: i64,
    ) -> Result<Answer, Fault> {
        crate::money::pause::set(self, scope, era, input, now)
    }

    fn joint_accounts(
        &mut self,
        character: &CharacterId,
        one: Option<&fsx_domain::joint::JointAccountId>,
    ) -> Result<Result<Vec<fsx_core::money::JointView>, Refusal>, Fault> {
        crate::money::joint::views(self, character, one)
    }

    fn joint_history(
        &mut self,
        character: &CharacterId,
        account: &fsx_domain::joint::JointAccountId,
        before: Option<(u64, u32)>,
        limit: u32,
    ) -> Result<Result<Vec<fsx_core::money::HistoryEntry>, Refusal>, Fault> {
        crate::money::joint::history(self, character, account, before, limit)
    }

    fn ledger_head(&mut self) -> Result<u64, Fault> {
        if self.economy.is_none() {
            return Ok(0);
        }
        crate::money::changes::head(self)
    }

    fn money_changes(&mut self, after: u64) -> Result<Vec<fsx_core::money::MoneyChange>, Fault> {
        if self.economy.is_none() {
            return Ok(Vec::new());
        }
        crate::money::changes::since(self, after)
    }
}
