// SPDX-License-Identifier: GPL-3.0-only
//! The shop module at the server boundary: the `[merchants]` and `[offers]`
//! settings and each resource's allowed offers, the `shop.offer` and
//! `shop.purchase` calls, catalog syncing at `init`, `migrate --apply` and
//! `serve`, and the offline command `shop stock` (merchant balances
//! use `money open --merchant`).

use crate::config::{Config, ConfigError, Resource};
use crate::{Failure, log};
use fsx_core::executor::{At, Command, ShopCommand};
use fsx_core::outcome::Refusal;
use fsx_domain::group_policy::Policy;
use fsx_domain::groups::{Grade, GroupId};
use fsx_domain::inventory::{ContainerLimits, ItemId, Note};
use fsx_domain::shop::{
    Access, MerchantDef, MerchantId, OfferId, OfferVersion, Purchase, Requirement, ShopCatalog,
    StockGrant, Terms,
};
use fsx_protocol::{Object, Value};
use fsx_storage::rusqlite::Connection;
use fsx_storage::shop::{catalog, stock};
use fsx_storage::tx::Transaction;
use fsx_storage::{Access as DbAccess, StorageError};
use fsx_types::{Amount, ErrorCode, OperationId, OperatorName, Quantity, ResourceName};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;

pub(crate) const USAGE: &str = "usage:
  fsx-server shop stock --config FILE --merchant ID --item ID --quantity N --reason TEXT --operator NAME
  fsx-server money open --config FILE --merchant ID --amount N --reason TEXT --operator NAME";

/// `[merchants.<id>]`: a merchant's stock container limits.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawMerchant {
    slot_limit: u32,
    mass_limit_g: u32,
}

/// `[offers."<id>"]`: the active version of one offer.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawOffer {
    version: i64,
    merchant: String,
    item: String,
    unit_price: String,
    currency: String,
    max_quantity: i64,
    access: String,
    /// Optional policy: a membership of this group, at `min_grade` (default
    /// 0) or above, and with `on_duty` that group as the duty primary.
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    min_grade: Option<i64>,
    #[serde(default)]
    on_duty: Option<bool>,
}

/// The effective shop configuration.
#[derive(Clone, Debug, Serialize)]
pub struct ShopConfig {
    pub merchants: BTreeMap<String, MerchantConfig>,
    pub offers: BTreeMap<String, OfferConfig>,
    /// The same settings as validated domain values.
    #[serde(skip)]
    pub catalog: ShopCatalog,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct MerchantConfig {
    pub slot_limit: u32,
    pub mass_limit_g: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct OfferConfig {
    pub version: u32,
    pub merchant: String,
    pub item: String,
    pub unit_price: String,
    pub currency: String,
    pub max_quantity: u32,
    pub access: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_grade: Option<u8>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub on_duty: bool,
}

fn fail<T>(msg: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(msg.into()))
}

/// What the shop validation reads from the rest of the configuration.
pub(crate) struct Context<'a> {
    pub enabled: &'a [String],
    pub economy: Option<&'a crate::economy::Economy>,
    pub inventory: Option<&'a crate::inventory::InventoryConfig>,
    pub policy: &'a Policy,
    pub resources: &'a BTreeMap<String, Resource>,
}

/// Validate `[merchants]`, `[offers]` and each resource's `offers` list:
/// merchants and items exist, prices parse exactly, the currency matches
/// `[economy]`, groups resolve, and every allowed offer is configured.
pub(crate) fn config(
    merchants: BTreeMap<String, RawMerchant>,
    offers: BTreeMap<String, RawOffer>,
    cx: &Context<'_>,
) -> Result<Option<ShopConfig>, ConfigError> {
    let on = |m: &str| cx.enabled.iter().any(|e| e == m);
    if !on("shop") {
        if !merchants.is_empty() || !offers.is_empty() {
            return fail("merchants and offers need module shop, which is not enabled");
        }
        return Ok(None);
    }
    let (Some(economy), Some(inventory)) = (cx.economy, cx.inventory) else {
        return fail("the shop module needs the economy and inventory settings");
    };
    let mut out = ShopConfig {
        merchants: BTreeMap::new(),
        offers: BTreeMap::new(),
        catalog: ShopCatalog::default(),
    };
    for (key, raw) in merchants {
        let id = MerchantId::parse(&key).map_err(|e| ConfigError(format!("merchants: {e}")))?;
        let limits = ContainerLimits::new(raw.slot_limit, raw.mass_limit_g)
            .map_err(|e| ConfigError(format!("merchants.{id}: {e}")))?;
        out.catalog.merchants.push(MerchantDef { id, limits });
        out.merchants.insert(
            key,
            MerchantConfig {
                slot_limit: raw.slot_limit,
                mass_limit_g: raw.mass_limit_g,
            },
        );
    }
    for (key, raw) in offers {
        let id = OfferId::parse(&key).map_err(|e| ConfigError(format!("offers: {e}")))?;
        let terms = offer(&id, &raw, economy, inventory, cx)?;
        if !out.merchants.contains_key(terms.merchant.as_str()) {
            return fail(format!(
                "offers.\"{id}\".merchant: {} is not a configured merchant",
                terms.merchant
            ));
        }
        out.offers.insert(
            key,
            OfferConfig {
                version: terms.version.get(),
                merchant: raw.merchant,
                item: raw.item,
                unit_price: raw.unit_price,
                currency: raw.currency,
                max_quantity: terms.max_quantity.get(),
                access: raw.access,
                group: terms.requirement.as_ref().map(|r| r.group.to_string()),
                min_grade: terms.requirement.as_ref().map(|r| r.min_grade.get()),
                on_duty: terms.requirement.as_ref().is_some_and(|r| r.on_duty),
            },
        );
        out.catalog.offers.push(terms);
    }
    for (name, r) in cx.resources {
        for o in &r.offers {
            if !out.offers.contains_key(o) {
                return fail(format!(
                    "resources.{name}.offers: {o:.48} is not a configured offer"
                ));
            }
        }
    }
    Ok(Some(out))
}

/// One offer's terms, validated against the rest of the configuration.
fn offer(
    id: &OfferId,
    raw: &RawOffer,
    economy: &crate::economy::Economy,
    inventory: &crate::inventory::InventoryConfig,
    cx: &Context<'_>,
) -> Result<Terms, ConfigError> {
    let at = |field: &str| format!("offers.\"{id}\".{field}");
    let version = u32::try_from(raw.version)
        .ok()
        .and_then(|v| OfferVersion::new(v).ok())
        .ok_or_else(|| ConfigError(format!("{} must be from 1 to 2147483647", at("version"))))?;
    let merchant = MerchantId::parse(&raw.merchant)
        .map_err(|e| ConfigError(format!("{}: {e}", at("merchant"))))?;
    let item = ItemId::parse(&raw.item).map_err(|e| ConfigError(format!("{}: {e}", at("item"))))?;
    match inventory.items.get(item.as_str()) {
        None => return fail(format!("{}: {item} is not a configured item", at("item"))),
        // A merchant's stock holds fungible units only.
        Some(i) if i.unique => {
            return fail(format!(
                "{}: {item} is unique; a shop sells fungible items only",
                at("item")
            ));
        }
        Some(_) => {}
    }
    let unit_price = Amount::parse(&raw.unit_price).map_err(|_| {
        ConfigError(format!(
            "{} must be a canonical decimal string from 1 to 9000000000000 minor units",
            at("unit_price")
        ))
    })?;
    if raw.currency != economy.currency.as_str() {
        return fail(format!(
            "{} must be the configured economy currency {}",
            at("currency"),
            economy.currency
        ));
    }
    let max_quantity = u32::try_from(raw.max_quantity)
        .ok()
        .and_then(|n| Quantity::new(n).ok())
        .ok_or_else(|| ConfigError(format!("{} must be from 1 to 100", at("max_quantity"))))?;
    let access =
        Access::parse(&raw.access).map_err(|e| ConfigError(format!("{}: {e}", at("access"))))?;
    let requirement = requirement(raw, cx, &at)?;
    Ok(Terms {
        id: id.clone(),
        version,
        merchant,
        item,
        unit_price,
        currency: economy.currency,
        max_quantity,
        access,
        requirement,
    })
}

/// The optional group policy of an offer.
fn requirement(
    raw: &RawOffer,
    cx: &Context<'_>,
    at: &dyn Fn(&str) -> String,
) -> Result<Option<Requirement>, ConfigError> {
    let Some(group) = &raw.group else {
        if raw.min_grade.is_some() || raw.on_duty.is_some() {
            return fail(format!("{} and on_duty need a group", at("min_grade")));
        }
        return Ok(None);
    };
    if !cx.enabled.iter().any(|m| m == "groups") {
        return fail(format!(
            "{} needs module groups, which is not enabled",
            at("group")
        ));
    }
    let group = GroupId::parse(group).map_err(|e| ConfigError(format!("{}: {e}", at("group"))))?;
    let Some(def) = cx.policy.get(&group) else {
        return fail(format!(
            "{}: {group} is not a configured group",
            at("group")
        ));
    };
    let min_grade = u32::try_from(raw.min_grade.unwrap_or(0))
        .ok()
        .and_then(|n| Grade::new(n).ok())
        .filter(|g| def.defines(*g))
        .ok_or_else(|| {
            ConfigError(format!(
                "{} must be a grade of group {group}",
                at("min_grade")
            ))
        })?;
    Ok(Some(Requirement {
        group,
        min_grade,
        on_duty: raw.on_duty.unwrap_or(false),
    }))
}

fn invalid(message: &'static str) -> Refusal {
    Refusal::new(ErrorCode::InvalidArgument, message)
}

fn offer_id(input: &Object) -> Result<OfferId, Refusal> {
    match input.get("offerId") {
        Some(Value::Str(s)) => {
            OfferId::parse(s).map_err(|_| invalid("offerId is not a catalog key"))
        }
        _ => Err(invalid("offerId must be a string")),
    }
}

/// The executor command for a `shop.*` call, with its exact input.
pub(crate) fn command(
    method: &str,
    at: At,
    resource: ResourceName,
    input: &Object,
    operation: Option<OperationId>,
) -> Result<Command, Refusal> {
    let exact = |fields: &[&str]| {
        if input.keys().any(|k| !fields.contains(&k)) {
            return Err(invalid("unknown input field"));
        }
        if fields.iter().any(|f| input.get(f).is_none()) {
            return Err(invalid("a required input field is missing"));
        }
        Ok(())
    };
    Ok(Command::Shop(match method {
        "shop.offer" => {
            exact(&["offerId"])?;
            ShopCommand::Offer {
                at,
                offer: offer_id(input)?,
            }
        }
        "shop.purchase" => {
            exact(&["offerId", "offerVersion", "quantity"])?;
            let version = match input.get("offerVersion") {
                Some(Value::Int(n)) => OfferVersion::new(*n).ok(),
                _ => None,
            }
            .ok_or_else(|| invalid("offerVersion must be a positive integer"))?;
            let quantity = match input.get("quantity") {
                Some(Value::Int(n)) => Quantity::new(*n).ok(),
                _ => None,
            }
            .ok_or_else(|| invalid("quantity must be an integer from 1 to 100"))?;
            ShopCommand::Purchase {
                input: Purchase {
                    offer: offer_id(input)?,
                    version,
                    quantity,
                },
                at,
                resource,
                operation: operation.ok_or_else(|| invalid("operationId is required"))?,
            }
        }
        _ => return Err(Refusal::new(ErrorCode::Unsupported, "unknown method")),
    }))
}

/// Whether the resource may name the offer of a shop command. Checked before
/// any work is queued, so a refusal leaves no receipt.
pub(crate) fn allowed(command: &ShopCommand, resource: Option<&Resource>) -> Result<(), Refusal> {
    if resource.is_some_and(|r| r.offers.contains(command.offer().as_str())) {
        Ok(())
    } else {
        Err(Refusal::new(
            ErrorCode::Forbidden,
            "the resource may not use this offer",
        ))
    }
}

/// The wire `value` of `shop.offer`.
pub(crate) fn offer_value(t: &Terms) -> serde_json::Value {
    json!({
        "id": t.id.as_str(),
        "version": t.version.get(),
        "itemId": t.item.as_str(),
        "unitPrice": t.unit_price.to_string(),
        "currency": t.currency.as_str(),
        "maxQuantity": t.max_quantity.get(),
    })
}

fn plan_json(p: &catalog::ShopPlan) -> serde_json::Value {
    json!({
        "merchantsOpened": p.merchants,
        "walletsOpened": p.wallets,
        "offersDefined": p.defined,
        "offersActivated": p.activated,
        "offersRetired": p.retired,
    })
}

/// Seed or verify merchants, their stock containers and zero wallets, and
/// the offers. Nothing when the module is disabled. The caller holds the
/// world lock and has synced the item catalog. Never stocks or pays.
pub(crate) fn sync(
    cfg: &Config,
    conn: &mut Connection,
    now: i64,
) -> Result<Option<serde_json::Value>, StorageError> {
    let (Some(shop), Some(economy)) = (&cfg.shop, &cfg.economy) else {
        return Ok(None);
    };
    let plan = catalog::sync(conn, &shop.catalog, economy.currency, now)?;
    Ok(Some(synced(&plan)))
}

/// Log a sync that wrote, after its commit; the plan to report.
fn synced(plan: &catalog::ShopPlan) -> serde_json::Value {
    if !plan.is_empty() {
        log::event("shop.synced", plan_json(plan));
    }
    plan_json(plan)
}

/// What a sync would do, without writing; refuses a change that needs a
/// migration or a new offer version.
pub(crate) fn pending(
    cfg: &Config,
    conn: &Connection,
) -> Result<Option<serde_json::Value>, StorageError> {
    let (Some(shop), Some(economy)) = (&cfg.shop, &cfg.economy) else {
        return Ok(None);
    };
    Ok(Some(plan_json(&catalog::plan(
        conn,
        &shop.catalog,
        economy.currency,
    )?)))
}

/// `fsx-server shop ...`.
pub(crate) fn cli(args: &[String]) -> Result<serde_json::Value, Failure> {
    match args.first().map(String::as_str) {
        Some("stock") => {
            let (cfg, flags) = crate::load(
                &args[1..],
                &[
                    "--merchant",
                    "--item",
                    "--quantity",
                    "--reason",
                    "--operator",
                ],
            )?;
            stock_command(&cfg, &flags)
        }
        _ => Err(Failure::Usage(USAGE.into())),
    }
}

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
    if cfg.shop.is_none() {
        return Err(Failure::Refused(
            "the shop module is not enabled in this config".into(),
        ));
    }
    Ok(())
}

pub(crate) fn merchant_flag(flags: &[String]) -> Result<MerchantId, Failure> {
    MerchantId::parse(one(flags, "--merchant")?)
        .map_err(|e| Failure::Usage(format!("--merchant: {e}")))
}

/// What [`sync_all`] wrote, reported by [`Synced::report`] after commit.
struct Synced(
    Option<fsx_storage::inventory::catalog::CatalogPlan>,
    Option<catalog::ShopPlan>,
);

impl Synced {
    fn report(&self) {
        if let Some(plan) = &self.0 {
            crate::inventory::synced(plan);
        }
        if let Some(plan) = &self.1 {
            synced(plan);
        }
    }
}

/// Sync both catalogs inside the grant's transaction, so a configured
/// merchant exists before it is stocked and a refused grant leaves
/// both catalogs as they were.
fn sync_all(cfg: &Config, tx: &Transaction<'_>, now: i64) -> Result<Synced, StorageError> {
    let items = crate::inventory::sync_in(cfg, tx, now)?;
    let shop = match (&cfg.shop, &cfg.economy) {
        (Some(shop), Some(economy)) => {
            Some(catalog::sync_in(tx, &shop.catalog, economy.currency, now)?)
        }
        _ => None,
    };
    Ok(Synced(items, shop))
}

/// Stock a merchant: offline, audited, idempotent by merchant, item and
/// reason.
fn stock_command(cfg: &Config, flags: &[String]) -> Result<serde_json::Value, Failure> {
    let merchant = merchant_flag(flags)?;
    let item =
        ItemId::parse(one(flags, "--item")?).map_err(|e| Failure::Usage(format!("--item: {e}")))?;
    let quantity = fsx_types::num::parse_decimal(
        "quantity",
        one(flags, "--quantity")?,
        u64::from(fsx_domain::shop::MAX_STOCK_GRANT),
    )
    .ok()
    .and_then(|n| u32::try_from(n).ok())
    .filter(|n| *n >= 1)
    .ok_or_else(|| Failure::Usage("--quantity must be from 1 to 6400".into()))?;
    let note = Note::parse(one(flags, "--reason")?)
        .map_err(|e| Failure::Usage(format!("--reason: {e}")))?;
    let operator = crate::operator(flags)?;
    module_on(cfg)?;
    let grant = StockGrant::new(merchant, item, quantity, note)
        .map_err(|e| Failure::Usage(e.to_string()))?;
    let (lock, mut conn) = crate::open_owned(cfg, DbAccess::ReadWrite)?;
    let info = fsx_storage::identify(&conn, &cfg.world)?;
    let now = crate::unix_now();
    let (synced, stocked) = fsx_storage::offline::grant(&mut conn, |tx| {
        let synced = sync_all(cfg, tx, now)?;
        let stocked = stock::stock_in(tx, &info.era, &grant, &operator, now)?;
        let wrote = !stocked.duplicate;
        Ok(((synced, stocked), wrote))
    })?;
    drop(conn);
    drop(lock);
    synced.report();
    if !stocked.duplicate {
        log::event(
            "shop.stocked",
            json!({"sequence": stocked.sequence, "merchant": grant.merchant.as_str(),
                   "item": grant.item.as_str(), "quantity": quantity}),
        );
    }
    Ok(json!({
        "ok": true,
        "world": cfg.world.as_str(),
        "merchantId": grant.merchant.as_str(),
        "operator": operator.as_str(),
        "operationId": stocked.operation.as_str(),
        "sequence": stocked.sequence.to_string(),
        "duplicate": stocked.duplicate,
        "stocked": stocked.result,
    }))
}

/// `money open --merchant`: a merchant's audited opening balance from the
/// clearing wallet, offline and idempotent per merchant.
pub(crate) fn open_merchant(
    cfg: &Config,
    economy: &crate::economy::Economy,
    merchant: &MerchantId,
    amount: Amount,
    reason: &str,
    operator: &OperatorName,
) -> Result<serde_json::Value, Failure> {
    module_on(cfg)?;
    let (lock, mut conn) = crate::open_owned(cfg, DbAccess::ReadWrite)?;
    fsx_storage::identify(&conn, &cfg.world)?;
    fsx_storage::economy::check_currency(&conn, economy.currency)?;
    let now = crate::unix_now();
    let settings = crate::money_ext::settings(cfg).unwrap_or_else(|| economy.settings());
    let (synced, o) = fsx_storage::offline::grant(&mut conn, |tx| {
        let synced = sync_all(cfg, tx, now)?;
        let o = stock::open_merchant_in(tx, &settings, merchant, amount, reason, operator, now)?;
        let created = o.created;
        Ok(((synced, o), created))
    })?;
    drop(conn);
    drop(lock);
    synced.report();
    log::event(
        "money.opened",
        json!({"created": o.created, "ledgerId": o.ledger_id}),
    );
    Ok(json!({
        "ok": true,
        "created": o.created,
        "operator": operator.as_str(),
        "opening": {
            "merchantId": o.merchant.as_str(),
            "amount": o.amount.to_string(),
            "currency": o.currency.as_str(),
            "ledgerId": o.ledger_id,
            "sequence": o.sequence.to_string(),
        },
        "clearingBalance": o.clearing.to_string(),
    }))
}
