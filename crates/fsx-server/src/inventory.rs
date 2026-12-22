// SPDX-License-Identifier: GPL-3.0-only
//! The inventory module at the server boundary: the `[items.<id>]` and
//! `[inventory.default_bag]` settings, with `[items.<id>.use]`, the
//! `inventory.list`, `inventory.move` and `inventory.use` calls, catalog
//! syncing at `init`, `migrate --apply` and `serve`, and the offline operator
//! commands `inventory issue` and `inventory reconcile`.

use crate::config::{Config, ConfigError};
use crate::{Failure, log};
use fsx_core::executor::{At, Command, StatusCommand};
use fsx_core::outcome::Refusal;
use fsx_core::storage::StackView;
use fsx_domain::inventory::{
    Catalog, ContainerLimits, ContainerSlot, ContainerVersion, Issue, ItemDefinition, ItemId,
    ItemSpec, Label, MoveStack, Note,
};
use fsx_domain::status::{ItemUse, StatusId, UseItem};
use fsx_protocol::{Object, Value};
use fsx_storage::inventory::{catalog, issue, reconcile, stashes};
use fsx_storage::rusqlite::Connection;
use fsx_storage::tx::Transaction;
use fsx_storage::{Access, StorageError};
use fsx_types::{CharacterId, ErrorCode, OperationId, Quantity, ResourceName};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;

pub(crate) const USAGE: &str = "usage:
  fsx-server inventory issue --config FILE --character ID --item ID --quantity N --reason TEXT --operator NAME
  fsx-server inventory reconcile --config FILE";

/// `[items.<id>]`: one item definition.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawItem {
    label: String,
    mass_g: u32,
    stack_limit: u32,
    /// `[items.<id>.use]`: an item without one can't be used.
    #[serde(default, rename = "use")]
    use_: Option<RawUse>,
    /// Each unit is an instance with metadata; needs `stack_limit = 1`.
    #[serde(default)]
    unique: Option<bool>,
    /// `[items.<id>.weapon]`.
    #[serde(default)]
    weapon: Option<crate::items::RawWeapon>,
}

/// `[items.<id>.use]`: units removed per use and status changes in points.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUse {
    #[serde(default)]
    consume: Option<i64>,
    #[serde(default)]
    status: Option<BTreeMap<String, i64>>,
    /// The resource the inventory screen asks to perform the use.
    #[serde(default)]
    handler: Option<String>,
}

/// `[inventory]`: module settings.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawInventory {
    default_bag: Option<RawBag>,
    /// `[inventory.drops]`: ground drops, optional.
    drops: Option<crate::containers_config::RawDrops>,
}

/// `[inventory.default_bag]`: the limits a new character's bag opens with.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBag {
    slot_limit: u32,
    mass_limit_g: u32,
}

/// The effective inventory configuration.
#[derive(Clone, Debug, Serialize)]
pub struct InventoryConfig {
    pub default_bag: BagConfig,
    pub items: BTreeMap<String, ItemConfig>,
    /// `[inventory.drops]`; omitted from the digest input when absent, so a
    /// configuration without drops keeps its digest.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drops: Option<crate::containers_config::DropsConfig>,
    /// `[stashes.<id>]`; omitted from the digest input when empty.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub stashes: BTreeMap<String, crate::containers_config::StashConfig>,
    /// The same settings as validated domain values.
    #[serde(skip)]
    pub catalog: Catalog,
    /// Each usable item's `[items.<id>.use]`, validated.
    #[serde(skip)]
    pub uses: BTreeMap<ItemId, ItemUse>,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct BagConfig {
    pub slot_limit: u32,
    pub mass_limit_g: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct ItemConfig {
    pub label: String,
    pub mass_g: u32,
    pub stack_limit: u32,
    /// Omitted from the digest input when absent, so an item without a use
    /// keeps its digest.
    #[serde(rename = "use", skip_serializing_if = "Option::is_none")]
    pub use_: Option<UseConfig>,
    /// Omitted from the digest input when false or absent, so existing
    /// items keep their digest.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unique: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weapon: Option<crate::items::WeaponConfig>,
}

/// One item's use as configured.
#[derive(Clone, Debug, Serialize)]
pub struct UseConfig {
    pub consume: u32,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub status: BTreeMap<String, i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handler: Option<String>,
}

/// Default units removed per use.
const DEFAULT_CONSUME: i64 = 1;

/// Validate one `[items.<id>.use]`: consume 0–100, and each status change
/// −1,000 to 1,000 points for a configured status, which needs the status
/// module. A status still named here cannot be removed from the config.
fn item_use(
    id: &ItemId,
    raw: RawUse,
    statuses: Option<&crate::needs::StatusConfig>,
    resources: &BTreeMap<String, crate::config::Resource>,
) -> Result<(UseConfig, ItemUse), ConfigError> {
    // The handler performs the use itself: a configured resource that holds
    // inventory.use.
    if let Some(h) = &raw.handler
        && !resources
            .get(h)
            .is_some_and(|r| r.grants.contains("inventory.use"))
    {
        return fail(format!(
            "items.{id}.use.handler must name a configured resource with the inventory.use grant"
        ));
    }
    let consume = raw.consume.unwrap_or(DEFAULT_CONSUME);
    let consume = u32::try_from(consume)
        .ok()
        .filter(|c| *c <= fsx_domain::status::MAX_CONSUME)
        .ok_or_else(|| ConfigError(format!("items.{id}.use.consume must be from 0 to 100")))?;
    let mut effects = Vec::new();
    let mut shown = BTreeMap::new();
    if let Some(table) = raw.status {
        let Some(statuses) = statuses else {
            return fail(format!(
                "items.{id}.use.status needs module status, which is not enabled"
            ));
        };
        for (key, points) in table {
            // An invalid key is not echoed: only the reason is reported.
            let status = StatusId::parse(&key)
                .map_err(|e| ConfigError(format!("items.{id}.use.status: {e}")))?;
            if !statuses.has(status.as_str()) {
                return fail(format!(
                    "items.{id}.use.status.{status} is not a configured status"
                ));
            }
            let limit = fsx_domain::status::MAX_EFFECT_POINTS;
            if !(-limit..=limit).contains(&points) {
                return fail(format!(
                    "items.{id}.use.status.{status} must be from -1000 to 1000 points"
                ));
            }
            shown.insert(key, points);
            effects.push((status, points));
        }
    }
    let parsed =
        ItemUse::new(consume, effects).map_err(|e| ConfigError(format!("items.{id}.use: {e}")))?;
    Ok((
        UseConfig {
            consume,
            status: shown,
            handler: raw.handler,
        },
        parsed,
    ))
}

fn fail<T>(msg: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(msg.into()))
}

/// Validate `[items]` and `[inventory]` against the enabled modules. Both
/// belong to the inventory module; a bag needs explicit limits.
pub(crate) fn config(
    items: BTreeMap<String, RawItem>,
    inventory: Option<RawInventory>,
    enabled: &[String],
    statuses: Option<&crate::needs::StatusConfig>,
    resources: &BTreeMap<String, crate::config::Resource>,
) -> Result<Option<InventoryConfig>, ConfigError> {
    if !enabled.iter().any(|m| m == "inventory") {
        if !items.is_empty() || inventory.is_some() {
            return fail(
                "items and inventory settings need module inventory, which is not enabled",
            );
        }
        return Ok(None);
    }
    let (bag, drops) = match inventory {
        Some(i) => (i.default_bag, i.drops),
        None => (None, None),
    };
    let Some(bag) = bag else {
        return fail("inventory.default_bag is required when the inventory module is enabled");
    };
    let drops = crate::containers_config::drops(drops)?;
    let limits = ContainerLimits::new(bag.slot_limit, bag.mass_limit_g)
        .map_err(|e| ConfigError(format!("inventory.default_bag: {e}")))?;
    let mut defs = Vec::new();
    let mut shown = BTreeMap::new();
    let mut uses = BTreeMap::new();
    // Which configured items are fungible, for weapon ammunition.
    let fungible: BTreeMap<String, bool> = items
        .iter()
        .map(|(k, r)| (k.clone(), !r.unique.unwrap_or(false)))
        .collect();
    let fungible = |k: &str| fungible.get(k).copied();
    for (key, raw) in items {
        // An invalid key is not echoed: only the reason is reported.
        let id = ItemId::parse(&key).map_err(|e| ConfigError(format!("items: {e}")))?;
        let label =
            Label::parse(&raw.label).map_err(|e| ConfigError(format!("items.{id}: {e}")))?;
        let unique = raw.unique.unwrap_or(false);
        if unique && raw.stack_limit != 1 {
            return fail(format!(
                "items.{id}.unique needs stack_limit = 1: each unit is an instance"
            ));
        }
        let spec = if unique {
            ItemSpec::unique(raw.mass_g)
        } else {
            ItemSpec::new(raw.mass_g, raw.stack_limit)
        }
        .map_err(|e| ConfigError(format!("items.{id}: {e}")))?;
        let weapon = match raw.weapon {
            Some(w) => Some(crate::items::weapon(&id, w, &fungible)?.0),
            None => None,
        };
        let use_ = match raw.use_ {
            Some(u) => {
                let (shown_use, parsed) = item_use(&id, u, statuses, resources)?;
                uses.insert(id.clone(), parsed);
                Some(shown_use)
            }
            None => None,
        };
        shown.insert(
            key,
            ItemConfig {
                label: raw.label,
                mass_g: raw.mass_g,
                stack_limit: raw.stack_limit,
                use_,
                unique,
                weapon,
            },
        );
        defs.push(ItemDefinition { id, label, spec });
    }
    Ok(Some(InventoryConfig {
        default_bag: BagConfig {
            slot_limit: bag.slot_limit,
            mass_limit_g: bag.mass_limit_g,
        },
        items: shown,
        drops,
        stashes: BTreeMap::new(),
        catalog: Catalog {
            bag: limits,
            items: defs,
        },
        uses,
    }))
}

fn invalid(message: &'static str) -> Refusal {
    Refusal::new(ErrorCode::InvalidArgument, message)
}

fn int(input: &Object, name: &str) -> Option<u32> {
    match input.get(name) {
        Some(Value::Int(n)) => Some(*n),
        _ => None,
    }
}

/// The executor command for an `inventory.*` call, with its input validated.
pub(crate) fn command(
    method: &str,
    at: At,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    match method {
        "inventory.move" => {
            const FIELDS: [&str; 6] = [
                "fromSlot",
                "toSlot",
                "itemId",
                "quantity",
                "expectedVersion",
                "instanceId",
            ];
            if input.keys().any(|k| !FIELDS.contains(&k)) {
                return Err(invalid("unknown input field"));
            }
            let slot = |name| {
                int(input, name)
                    .and_then(|n| ContainerSlot::new(n).ok())
                    .ok_or_else(|| invalid("fromSlot and toSlot must be integers from 1 to 64"))
            };
            let (from, to) = (slot("fromSlot")?, slot("toSlot")?);
            let item = match input.get("itemId") {
                Some(Value::Str(s)) => {
                    ItemId::parse(s).map_err(|_| invalid("itemId is not a catalog key"))?
                }
                _ => return Err(invalid("itemId must be a string")),
            };
            let quantity = int(input, "quantity")
                .and_then(|n| Quantity::new(n).ok())
                .ok_or_else(|| invalid("quantity must be an integer from 1 to 100"))?;
            let expected = match input.get("expectedVersion") {
                Some(Value::Str(s)) => ContainerVersion::parse(s)
                    .map_err(|_| invalid("expectedVersion must be a positive decimal string"))?,
                _ => return Err(invalid("expectedVersion must be a decimal string")),
            };
            let input = MoveStack::new(from, to, item, quantity, expected)
                .map_err(|_| invalid("fromSlot and toSlot must differ"))?
                .with_instance(crate::items::instance(input)?);
            Ok(Command::MoveInventory {
                at,
                resource,
                operation: operation.ok_or_else(|| invalid("operationId is required"))?,
                input,
            })
        }
        "inventory.use" => {
            const FIELDS: [&str; 4] = ["slot", "itemId", "expectedVersion", "instanceId"];
            if input.keys().any(|k| !FIELDS.contains(&k)) {
                return Err(invalid("unknown input field"));
            }
            let slot = int(input, "slot")
                .and_then(|n| ContainerSlot::new(n).ok())
                .ok_or_else(|| invalid("slot must be an integer from 1 to 64"))?;
            let item = match input.get("itemId") {
                Some(Value::Str(s)) => {
                    ItemId::parse(s).map_err(|_| invalid("itemId is not a catalog key"))?
                }
                _ => return Err(invalid("itemId must be a string")),
            };
            let expected = match input.get("expectedVersion") {
                Some(Value::Str(s)) => ContainerVersion::parse(s)
                    .map_err(|_| invalid("expectedVersion must be a positive decimal string"))?,
                _ => return Err(invalid("expectedVersion must be a decimal string")),
            };
            Ok(StatusCommand::UseItem {
                at,
                resource,
                operation: operation.ok_or_else(|| invalid("operationId is required"))?,
                input: UseItem::new(slot, item, expected)
                    .with_instance(crate::items::instance(input)?),
            }
            .into())
        }
        _ => Err(Refusal::new(ErrorCode::Unsupported, "unknown method")),
    }
}

/// The wire `value` of one `inventory.list` page.
pub(crate) fn page_value(
    version: ContainerVersion,
    items: &[StackView],
    next: Option<String>,
) -> serde_json::Value {
    let mut v = json!({
        "version": version.to_string(),
        "items": items.iter().map(stack_value).collect::<Vec<_>>(),
    });
    if let Some(next) = next {
        v["nextCursor"] = next.into();
    }
    v
}

/// One stack on the wire: a unique stack also carries its `instanceId` and
/// `metadata`.
pub(crate) fn stack_value(s: &StackView) -> serde_json::Value {
    let mut v = json!({
        "slot": s.slot.get(),
        "itemId": s.item.as_str(),
        "label": s.label,
        "quantity": s.quantity,
    });
    if let Some((id, metadata)) = &s.instance {
        v["instanceId"] = id.as_str().into();
        v["metadata"] = metadata.value().clone();
    }
    v
}

fn plan_json(p: &catalog::CatalogPlan) -> serde_json::Value {
    json!({
        "defined": p.defined,
        "changed": p.changed,
        "bagDefaults": p.bag_defaults,
        "bagsOpened": p.bags_to_open,
    })
}

/// Seed or verify the configured definitions and bag defaults. Nothing when
/// the module is disabled. The caller holds the world lock.
pub(crate) fn sync(
    cfg: &Config,
    conn: &mut Connection,
    now: i64,
) -> Result<Option<serde_json::Value>, StorageError> {
    let Some(inv) = &cfg.inventory else {
        return Ok(None);
    };
    let plan = catalog::sync(conn, &inv.catalog, now)?;
    let stashes = stashes::sync(conn, &crate::containers_config::defs(&inv.stashes), now)?;
    let mut out = synced(&plan);
    out["stashes"] = stashes_synced(&stashes);
    Ok(Some(out))
}

fn stashes_json(p: &stashes::StashPlan) -> serde_json::Value {
    json!({
        "defined": p.defined,
        "changed": p.changed,
        "opened": p.opened,
        "limits": p.limits,
        "removed": p.removed,
    })
}

/// Log a stash sync that wrote; the plan to report.
fn stashes_synced(plan: &stashes::StashPlan) -> serde_json::Value {
    if !plan.is_empty() {
        log::event("inventory.stashes_synced", stashes_json(plan));
    }
    stashes_json(plan)
}

/// [`sync`] inside the caller's transaction (an offline grant). The caller
/// reports the plan with [`synced`] once it commits.
pub(crate) fn sync_in(
    cfg: &Config,
    tx: &Transaction<'_>,
    now: i64,
) -> Result<Option<catalog::CatalogPlan>, StorageError> {
    let Some(inv) = &cfg.inventory else {
        return Ok(None);
    };
    Ok(Some(catalog::sync_in(tx, &inv.catalog, now)?))
}

/// Log a sync that wrote, after its commit; the plan to report.
pub(crate) fn synced(plan: &catalog::CatalogPlan) -> serde_json::Value {
    if !plan.is_empty() {
        log::event("inventory.synced", plan_json(plan));
    }
    plan_json(plan)
}

/// What a sync would do, without writing; refuses a change that needs a
/// migration.
pub(crate) fn pending(
    cfg: &Config,
    conn: &Connection,
) -> Result<Option<serde_json::Value>, StorageError> {
    let Some(inv) = &cfg.inventory else {
        return Ok(None);
    };
    let mut out = plan_json(&catalog::plan(conn, &inv.catalog)?);
    let defs = crate::containers_config::defs(&inv.stashes);
    out["stashes"] = stashes_json(&stashes::plan(conn, &defs)?);
    // What serve does with the open drops before it accepts calls.
    let open = fsx_storage::inventory::drops::open_count(conn)?;
    out["drops"] = match &inv.drops {
        Some(d) => json!({"open": open, "clearOnRestart": d.clear_on_restart,
                          "lifetimeMinutes": d.lifetime_minutes,
                          "cleared": if d.clear_on_restart { open } else { 0 }}),
        None => json!({"open": open, "configured": false, "cleared": 0}),
    };
    Ok(Some(out))
}

/// `fsx-server inventory ...`.
pub(crate) fn cli(args: &[String]) -> Result<serde_json::Value, Failure> {
    match args.first().map(String::as_str) {
        Some("issue") => {
            let (cfg, flags) = crate::load(&args[1..], &ISSUE_FLAGS)?;
            issue_command(&cfg, &flags)
        }
        Some("reconcile") => {
            let (cfg, _) = crate::load(&args[1..], &[])?;
            reconcile_command(&cfg)
        }
        _ => Err(Failure::Usage(USAGE.into())),
    }
}

pub(crate) const ISSUE_FLAGS: [&str; 5] = [
    "--character",
    "--item",
    "--quantity",
    "--reason",
    "--operator",
];

/// The single value of a required flag.
fn one<'a>(flags: &'a [String], name: &str) -> Result<&'a str, Failure> {
    let mut found = flags
        .iter()
        .filter_map(|f| f.strip_prefix(name).and_then(|rest| rest.strip_prefix('=')));
    match (found.next(), found.next()) {
        (Some(v), None) => Ok(v),
        (Some(_), Some(_)) => Err(Failure::Usage(format!("{name} given twice"))),
        (None, _) => Err(Failure::Usage(format!("{name} is required\n{USAGE}"))),
    }
}

fn module_on(cfg: &Config) -> Result<(), Failure> {
    if cfg.inventory.is_none() {
        return Err(Failure::Refused(
            "the inventory module is not enabled in this config".into(),
        ));
    }
    Ok(())
}

/// Issue stock into a character's bag: offline, audited, idempotent.
fn issue_command(cfg: &Config, flags: &[String]) -> Result<serde_json::Value, Failure> {
    let character = CharacterId::parse(one(flags, "--character")?)
        .map_err(|e| Failure::Usage(format!("--character: {e}")))?;
    let item =
        ItemId::parse(one(flags, "--item")?).map_err(|e| Failure::Usage(format!("--item: {e}")))?;
    let quantity = fsx_types::num::parse_decimal("quantity", one(flags, "--quantity")?, 100)
        .ok()
        .and_then(|n| u32::try_from(n).ok())
        .and_then(|n| Quantity::new(n).ok())
        .ok_or_else(|| Failure::Usage("--quantity must be from 1 to 100".into()))?;
    let note = Note::parse(one(flags, "--reason")?)
        .map_err(|e| Failure::Usage(format!("--reason: {e}")))?;
    let operator = crate::operator(flags)?;
    module_on(cfg)?;
    let (lock, mut conn) = crate::open_owned(cfg, Access::ReadWrite)?;
    let info = fsx_storage::identify(&conn, &cfg.world)?;
    let now = crate::unix_now();
    let grant = Issue {
        item,
        quantity,
        note,
    };
    // The catalog sync and the issuance share one transaction: a refused
    // grant, such as an unknown character, writes nothing.
    let (plan, issued) = fsx_storage::offline::grant(&mut conn, |tx| {
        let plan = sync_in(cfg, tx, now)?;
        let issued = issue::issue_in(tx, &info.era, &character, &grant, &operator, now)?;
        let wrote = !issued.duplicate;
        Ok(((plan, issued), wrote))
    })?;
    drop(conn);
    drop(lock);
    if let Some(plan) = &plan {
        synced(plan);
    }
    if !issued.duplicate {
        log::event(
            "inventory.issued",
            json!({"sequence": issued.sequence, "item": grant.item.as_str(), "quantity": quantity.get()}),
        );
    }
    Ok(json!({
        "ok": true,
        "world": cfg.world.as_str(),
        "characterId": character.as_str(),
        "operator": operator.as_str(),
        "operationId": issued.operation.as_str(),
        "sequence": issued.sequence.to_string(),
        "duplicate": issued.duplicate,
        "issued": issued.result,
    }))
}

/// Run the inventory reconcile checks read-only. A failed check exits 2:
/// the operator investigates before serving again.
fn reconcile_command(cfg: &Config) -> Result<serde_json::Value, Failure> {
    let conn = fsx_storage::open(&cfg.storage.path, Access::ReadOnly)?;
    fsx_storage::identify(&conn, &cfg.world)?;
    let report = reconcile::reconcile(&conn, cfg.inventory.is_some())?;
    if !report.passed() {
        return Err(Failure::Refused(format!(
            "inventory reconcile failed: {}",
            report.failed().join(", ")
        )));
    }
    Ok(json!({
        "ok": true,
        "world": cfg.world.as_str(),
        "passed": true,
        "checks": report.checks.iter().map(|(n, ok)| ((*n).to_owned(), json!(ok))).collect::<serde_json::Map<_, _>>(),
        "containers": report.containers,
        "stacks": report.stacks,
        "units": report.units,
        "movements": report.movements,
    }))
}
