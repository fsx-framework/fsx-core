// SPDX-License-Identifier: GPL-3.0-only
//! Operator configuration. Versioned TOML, validated whole before any storage
//! is touched, immutable for the life of the process.

use crate::modules::{self, RECEIPT_GRANTS};
use fsx_domain::group_policy::{GroupDef, Policy};
use fsx_domain::groups::{Grade, GroupId, GroupType, Label, MAX_TYPES, TypeRules};
use fsx_types::{WorldId, check_token};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

#[path = "config_limits.rs"]
mod config_limits;
pub use config_limits::{Limits, Rate, Rates};
use config_limits::{RawLimits, limits};

#[path = "config_policy.rs"]
mod config_policy;
use config_policy::merge_policy;
pub(crate) use config_policy::policy_tables;
pub use config_policy::{own_resource_names, policy_key, policy_path};

pub const CONFIG_VERSION: u32 = 1;
/// Room for a few thousand items: a server that moves over brings its own.
pub const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
pub const WIRE_VERSIONS: &[&str] = &["1.0"];
pub const RESERVE_MIB: std::ops::RangeInclusive<u32> = 64..=1_048_576;

/// A configuration the operator must fix. The message names the setting and
/// the reason, never the file's contents.
#[derive(Debug, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

fn fail<T>(msg: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(msg.into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    config_version: u32,
    world: String,
    /// The generated `[resources.<name>]` file, relative to this one.
    #[serde(default)]
    resource_policy: Option<String>,
    modules: Vec<String>,
    storage: RawStorage,
    adapter: RawAdapter,
    #[serde(default)]
    groups: RawGroups,
    #[serde(default)]
    resources: BTreeMap<String, RawResource>,
    #[serde(default)]
    limits: RawLimits,
    #[serde(default)]
    economy: Option<crate::economy::RawEconomy>,
    #[serde(default)]
    items: BTreeMap<String, crate::inventory::RawItem>,
    #[serde(default)]
    inventory: Option<crate::inventory::RawInventory>,
    #[serde(default)]
    merchants: BTreeMap<String, crate::shop::RawMerchant>,
    #[serde(default)]
    offers: BTreeMap<String, crate::shop::RawOffer>,
    #[serde(default)]
    stashes: BTreeMap<String, crate::containers_config::RawStash>,
    #[serde(default)]
    status: BTreeMap<String, crate::needs::RawStatus>,
    #[serde(default)]
    identity: Option<crate::identity_ext::RawIdentity>,
    #[serde(default)]
    staff: BTreeMap<String, crate::identity_ext::RawStaff>,
    /// `[vehicles]`.
    #[serde(default)]
    vehicles: Option<crate::vehicles::RawVehicles>,
    /// `[licenses.<id>]`.
    #[serde(default)]
    licenses: BTreeMap<String, crate::identity_admin::RawLicense>,
    /// `[moderation]`.
    #[serde(default)]
    moderation: Option<crate::identity_admin::RawModeration>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStorage {
    path: String,
    reserve_mib: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAdapter {
    listen: String,
    credential_profile: String,
    wire_versions: Vec<String>,
    // The adapter's own settings (crate::adapter_ext).
    client_fields: Option<Vec<String>>,
    ace_principals: Option<bool>,
    ban_check: Option<bool>,
    ban_check_fail_open: Option<bool>,
    quick_calls: Option<bool>,
    renew_credentials: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawResource {
    #[serde(default)]
    pub(crate) requires: Vec<String>,
    #[serde(default)]
    pub(crate) grants: Vec<String>,
    /// Groups a `groups.manage` resource may manage.
    #[serde(default)]
    pub(crate) manage_groups: Option<Vec<String>>,
    /// Offers a `shop.read` or `shop.buy` resource may use.
    #[serde(default)]
    pub(crate) offers: Option<Vec<String>>,
    /// Stashes an `inventory.transfer` resource may open.
    #[serde(default)]
    pub(crate) stashes: Option<Vec<String>>,
    /// Other resources' namespaces a `data.read` resource may read.
    #[serde(default)]
    pub(crate) data_read: Option<Vec<String>>,
    /// Hourly budgets: item grants, vehicle registrations and money.
    #[serde(default)]
    pub(crate) budgets: Option<crate::items::RawBudgets>,
    /// Live runtime stashes a `stash.manage` resource may hold.
    #[serde(default)]
    pub(crate) stash_limit: Option<i64>,
}

/// `[groups.<id>]`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGroup {
    label: String,
    /// No grade manages the group when absent.
    #[serde(default)]
    manager_min_grade: Option<i64>,
    /// A label, or `{ label, salary, off_duty_pay }`.
    grades: BTreeMap<String, crate::money_ext::RawGrade>,
    /// A group account.
    #[serde(default)]
    account: Option<bool>,
    #[serde(default)]
    account_min_grade: Option<i64>,
    /// The group's type, `job` when absent.
    #[serde(default, rename = "type")]
    kind: Option<String>,
    /// Members start on duty when this is their job.
    #[serde(default)]
    default_duty: Option<bool>,
}

/// `[groups.types.<type>]`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGroupType {
    #[serde(default)]
    max_memberships: Option<i64>,
    #[serde(default)]
    primary: Option<bool>,
}

/// The `[groups]` table: `types` holds the type rules, every other key is
/// a group. A group cannot be named `types`.
#[derive(Default)]
struct RawGroups {
    types: BTreeMap<String, RawGroupType>,
    groups: BTreeMap<String, RawGroup>,
}

impl<'de> Deserialize<'de> for RawGroups {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<RawGroups, D::Error> {
        struct Tables;
        impl<'de> serde::de::Visitor<'de> for Tables {
            type Value = RawGroups;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a table of groups and their types")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut m: A,
            ) -> Result<RawGroups, A::Error> {
                let mut out = RawGroups::default();
                while let Some(key) = m.next_key::<String>()? {
                    if key == "types" {
                        out.types = m.next_value()?;
                    } else {
                        let group = m.next_value()?;
                        out.groups.insert(key, group);
                    }
                }
                Ok(out)
            }
        }
        d.deserialize_map(Tables)
    }
}

/// The validated, effective configuration.
#[derive(Clone, Debug, Serialize)]
pub struct Config {
    pub config_version: u32,
    #[serde(serialize_with = "as_str")]
    pub world: WorldId,
    /// `resource_policy` as written. Absent from the digest input without
    /// the key; with it, the digest covers the key and, through
    /// `resources`, every table the policy file holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_policy: Option<String>,
    /// The policy file, resolved against this file's directory.
    #[serde(skip)]
    pub policy_path: Option<PathBuf>,
    /// The resources whose tables came from the policy file.
    #[serde(skip)]
    pub policy_resources: BTreeSet<String>,
    /// Enabled modules in startup order: dependency, then name.
    pub modules: Vec<String>,
    pub storage: Storage,
    pub adapter: Adapter,
    /// Group definitions by ID. Omitted from the digest input when empty,
    /// so a configuration without groups keeps its digest.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub groups: BTreeMap<String, Group>,
    /// `[groups.types.<type>]`; omitted when none.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub group_types: BTreeMap<String, GroupTypeConfig>,
    /// The same definitions, validated, for seeding the world.
    #[serde(skip)]
    pub policy: Policy,
    pub resources: BTreeMap<String, Resource>,
    pub limits: Limits,
    /// Present exactly when the economy module is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub economy: Option<crate::economy::Economy>,
    /// Item definitions and bag defaults, when the inventory module is on.
    pub inventory: Option<crate::inventory::InventoryConfig>,
    /// Merchants and offers, when the shop module is on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shop: Option<crate::shop::ShopConfig>,
    /// Status definitions, when the status module is on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<crate::needs::StatusConfig>,
    /// Identity policy and staff roles; omitted from digest when default.
    #[serde(skip_serializing_if = "crate::identity_ext::IdentityConfig::is_default")]
    pub identity: crate::identity_ext::IdentityConfig,
    /// `[vehicles]`, when the vehicles module is on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vehicles: Option<crate::vehicles::VehiclesConfig>,
    /// Account kinds, payroll and group accounts; omitted from the digest
    /// input when nothing is configured.
    #[serde(skip_serializing_if = "crate::money_ext::MoneyConfig::is_default")]
    pub money: crate::money_ext::MoneyConfig,
    /// Licences and token matching; omitted from the digest input at their
    /// defaults.
    #[serde(skip_serializing_if = "crate::identity_admin::AdminConfig::is_default")]
    pub admin: crate::identity_admin::AdminConfig,
    /// The config file's directory; credential profiles resolve against it.
    #[serde(skip)]
    pub dir: PathBuf,
}

#[derive(Clone, Debug, Serialize)]
pub struct Storage {
    /// Resolved against the config file's directory.
    pub path: PathBuf,
    pub reserve_mib: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct Adapter {
    pub listen: SocketAddr,
    pub credential_profile: String,
    pub wire_versions: Vec<String>,
    /// Whether the core renews its credential profile by itself
    /// (`renewal.rs`). Left out of the digest input at the default.
    #[serde(skip_serializing_if = "is_true")]
    pub renew_credentials: bool,
    /// Settings the core hands to the adapter. Left out of the digest input
    /// at their defaults, so an older config keeps its digest.
    #[serde(skip_serializing_if = "crate::adapter_ext::Extensions::is_default")]
    pub ext: crate::adapter_ext::Extensions,
}

#[derive(Clone, Debug, Serialize)]
pub struct Resource {
    pub requires: BTreeSet<String>,
    pub grants: BTreeSet<String>,
    /// The explicit group filter for `groups.manage`; empty otherwise.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub manage_groups: BTreeSet<String>,
    /// The offers a shop resource may use; empty otherwise.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub offers: BTreeSet<String>,
    /// The stashes an `inventory.transfer` resource may open; empty
    /// otherwise, and then omitted from the digest input.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub stashes: BTreeSet<String>,
    /// Other resources' namespaces this resource may read via `data.get`.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub data_read: BTreeSet<String>,
    /// Hourly grant, registration and money budgets; omitted from the
    /// digest input when empty.
    #[serde(skip_serializing_if = "crate::items::Budgets::is_empty")]
    pub budgets: crate::items::Budgets,
    /// Live runtime stashes it may hold; left out of the digest input at
    /// the default.
    #[serde(skip_serializing_if = "is_default_stash_limit")]
    pub stash_limit: u32,
}

fn is_true(on: &bool) -> bool {
    *on
}

fn is_default_stash_limit(n: &u32) -> bool {
    *n == fsx_domain::stashes::DEFAULT_STASH_LIMIT
}

/// One configured group, as validated. Type and duty are left out of the
/// digest input at their defaults, so earlier configurations keep theirs.
#[derive(Clone, Debug, Serialize)]
pub struct Group {
    pub label: String,
    /// `None`: no grade manages the group.
    pub manager_min_grade: Option<u8>,
    /// Grade labels, indexed by grade.
    pub grades: Vec<String>,
    #[serde(rename = "type", skip_serializing_if = "is_job")]
    pub kind: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub default_duty: bool,
}

fn is_job(kind: &str) -> bool {
    kind == fsx_domain::groups::JOB
}

/// One configured group type.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct GroupTypeConfig {
    pub max_memberships: u8,
    pub primary: bool,
}

fn as_str<S: serde::Serializer>(w: &WorldId, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(w.as_str())
}

impl Config {
    /// SHA-256 of the effective configuration. Safe to report: it identifies
    /// a configuration without revealing it.
    pub fn digest(&self) -> String {
        let canonical = serde_json::to_vec(self).unwrap_or_default();
        ring::digest::digest(&ring::digest::SHA256, &canonical)
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

/// Read and validate the configuration file at `path`.
pub fn load(path: &Path) -> Result<Config, ConfigError> {
    let text = read(path, "config")?;
    parse(&text, base_dir(path))
}

/// The directory relative paths in the config file at `path` resolve against.
pub fn base_dir(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new("."))
}

/// Read a configuration file of at most 1 MiB of UTF-8. `what` names it in
/// messages: `config` or `resource_policy`.
pub fn read(path: &Path, what: &str) -> Result<String, ConfigError> {
    let shown = path.display();
    let meta = std::fs::metadata(path).map_err(|e| ConfigError(format!("{what} {shown}: {e}")))?;
    if !meta.is_file() {
        return fail(format!("{what} {shown} is not a file"));
    }
    if meta.len() > MAX_CONFIG_BYTES {
        return fail(format!("{what} exceeds 1 MiB"));
    }
    // Read at most one byte past the cap, in case the file grew since metadata.
    let mut text = String::new();
    std::io::Read::read_to_string(
        &mut std::io::Read::take(
            std::fs::File::open(path).map_err(|e| ConfigError(format!("{what} {shown}: {e}")))?,
            MAX_CONFIG_BYTES + 1,
        ),
        &mut text,
    )
    .map_err(|e| ConfigError(format!("{what} {shown}: {e}")))?;
    if text.len() as u64 > MAX_CONFIG_BYTES {
        return fail(format!("{what} exceeds 1 MiB"));
    }
    Ok(text)
}

/// `path` rebuilt from its components, so a path written with `/` in the
/// config or on the command line shows the platform's separator in every
/// message: `C:\fsx\demo\data\world.sqlite3`, never `...\data/world...`.
pub fn native(path: &Path) -> PathBuf {
    path.components().collect()
}

/// A TOML parse error as a message that names the line and never a value.
fn toml_error(text: &str, e: &toml::de::Error, what: &str, hint: &str) -> ConfigError {
    let line = e
        .span()
        .map(|s| text.get(..s.start).unwrap_or(text).lines().count().max(1));
    let reason = match duplicate_key(text, e.message(), e.span()) {
        Some(key) => format!("duplicate key {key}: each table and key may appear only once"),
        None => safe_reason(e.message()),
    };
    ConfigError(match line {
        Some(line) => format!("{what} line {line}: {reason}{hint}"),
        None => format!("{what}: {reason}{hint}"),
    })
}

/// Validate configuration text. Relative paths resolve against `base`, and
/// a `resource_policy` file is read from there.
pub fn parse(text: &str, base: &Path) -> Result<Config, ConfigError> {
    parse_inner(text, base, None)
}

/// Validate configuration text with `policy` as the text of its policy
/// file, whether or not the file exists or the key is set
/// (`fsx-server resources sync` checks a policy before writing it).
pub fn parse_with_policy(text: &str, base: &Path, policy: &str) -> Result<Config, ConfigError> {
    parse_inner(text, base, Some(policy))
}

fn parse_inner(text: &str, base: &Path, policy_text: Option<&str>) -> Result<Config, ConfigError> {
    let raw: Raw = toml::from_str(text).map_err(|e| toml_error(text, &e, "config", ""))?;
    if raw.config_version != CONFIG_VERSION {
        return fail(format!(
            "config_version {} is not supported; this build reads {CONFIG_VERSION}",
            raw.config_version
        ));
    }
    let world = WorldId::parse(&raw.world).map_err(|e| ConfigError(format!("world: {e}")))?;
    let modules = enabled_modules(&raw.modules)?;
    let storage = storage(raw.storage, base)?;
    let adapter = adapter(raw.adapter)?;
    let (groups, group_types, policy, group_money) = groups(raw.groups, &modules)?;
    let (raw_resources, policy_path, policy_resources) = merge_policy(
        raw.resources,
        raw.resource_policy.as_deref(),
        base,
        policy_text,
    )?;
    let mut resources = BTreeMap::new();
    let mut stash_filters = BTreeMap::new();
    for (name, mut r) in raw_resources {
        let filter = r.stashes.take();
        let resource = resource(&name, r, &modules, &groups)?;
        stash_filters.insert(name.clone(), filter);
        resources.insert(name, resource);
    }
    crate::adapter_ext::check_gate(&adapter.ext, &resources)?;
    let limits = limits(raw.limits)?;
    let mut raw_economy = raw.economy;
    let raw_money = raw_economy.as_mut().map(crate::money_ext::take);
    let economy = crate::economy::config(raw_economy, &modules)?;
    let money = crate::money_ext::config(raw_money, group_money, &modules)?;
    // Statuses first: an item's use names them.
    let status = crate::needs::config(raw.status, &modules)?;
    let mut inventory = crate::inventory::config(
        raw.items,
        raw.inventory,
        &modules,
        status.as_ref(),
        &resources,
    )?;
    crate::items::check_budget_items(&resources, inventory.as_ref())?;
    let vehicles = crate::vehicles::config(raw.vehicles, &modules)?;
    let stashes = crate::containers_config::stashes(raw.stashes, &modules, &policy)?;
    for (name, filter) in stash_filters {
        if let Some(r) = resources.get_mut(&name) {
            let list = crate::containers_config::stash_filter(&name, r, filter, &stashes)?;
            r.stashes = list;
        }
    }
    if let Some(inv) = inventory.as_mut() {
        inv.stashes = stashes;
    }
    let shop = crate::shop::config(
        raw.merchants,
        raw.offers,
        &crate::shop::Context {
            enabled: &modules,
            economy: economy.as_ref(),
            inventory: inventory.as_ref(),
            policy: &policy,
            resources: &resources,
        },
    )?;
    let identity = crate::identity_ext::config(
        raw.identity,
        raw.staff,
        &modules,
        inventory.as_ref(),
        &money,
    )?;
    let admin = crate::identity_admin::config(raw.licenses, raw.moderation, &groups)?;
    Ok(Config {
        config_version: raw.config_version,
        world,
        resource_policy: raw.resource_policy,
        policy_path,
        policy_resources,
        modules,
        storage,
        adapter,
        groups,
        group_types,
        policy,
        resources,
        limits,
        economy,
        inventory,
        shop,
        status,
        identity,
        vehicles,
        money,
        admin,
        dir: native(base),
    })
}

/// The key a duplicate-key error points at: the table header on its line,
/// such as `[economy]`, or else the key itself. Only key characters are
/// shown, never a value; anything else gives `None`.
fn duplicate_key(
    text: &str,
    message: &str,
    span: Option<std::ops::Range<usize>>,
) -> Option<String> {
    if !message.trim().starts_with("duplicate key") {
        return None;
    }
    let span = span?;
    let start = text.get(..span.start)?.rfind('\n').map_or(0, |i| i + 1);
    let line = text.get(start..)?.lines().next()?.trim();
    let shown = if line.starts_with("[[") {
        line.get(..line.find("]]")? + 2)?
    } else if line.starts_with('[') {
        line.get(..line.find(']')? + 1)?
    } else {
        text.get(span)?.trim()
    };
    let keyish = |c: char| c.is_ascii_alphanumeric() || "_-.\"' []".contains(c);
    (!shown.is_empty() && shown.len() <= 100 && shown.chars().all(keyish)).then(|| shown.to_owned())
}

/// Reduce a parser message to text that cannot carry a value from the file.
/// Key names are kept (an unknown or missing setting must be named); serde's
/// "invalid type: string \"...\"" and similar messages embed the offending
/// value, so only their "expected ..." part, which comes from the schema, is
/// kept.
fn safe_reason(message: &str) -> String {
    let message = message.trim();
    for prefix in ["unknown field", "missing field", "duplicate key"] {
        if message.starts_with(prefix) {
            let head = message.split(',').next().unwrap_or(prefix);
            return head.chars().take(120).collect();
        }
    }
    match message.rfind("expected ") {
        Some(i) if message.starts_with("invalid") => {
            let expected: String = message[i..].chars().take(80).collect();
            format!("a value has the wrong type or form; {expected}")
        }
        _ => "the file is not valid TOML for this schema".into(),
    }
}

fn enabled_modules(names: &[String]) -> Result<Vec<String>, ConfigError> {
    let mut chosen = Vec::new();
    for name in names {
        let Some(m) = modules::module(name) else {
            return fail(format!("modules: unknown module {name:.64}"));
        };
        if chosen.iter().any(|c: &modules::Module| c.name == m.name) {
            return fail(format!("modules: {name} is listed twice"));
        }
        if !m.implemented {
            return fail(format!("modules: {name} is not available in this build"));
        }
        chosen.push(*m);
    }
    if !chosen.iter().any(|m| m.name == "identity") {
        return fail("modules: identity is required");
    }
    modules::order(&chosen).map_err(|e| ConfigError(format!("modules: {e}")))
}

fn storage(raw: RawStorage, base: &Path) -> Result<Storage, ConfigError> {
    if raw.path.trim().is_empty() {
        return fail("storage.path is empty");
    }
    let path = native(&base.join(&raw.path));
    if path.is_dir() {
        return fail("storage.path names a directory; give the database file");
    }
    if !RESERVE_MIB.contains(&raw.reserve_mib) {
        return fail(format!(
            "storage.reserve_mib must be from {} to {}",
            RESERVE_MIB.start(),
            RESERVE_MIB.end()
        ));
    }
    Ok(Storage {
        path,
        reserve_mib: raw.reserve_mib,
    })
}

fn adapter(raw: RawAdapter) -> Result<Adapter, ConfigError> {
    let listen: SocketAddr = raw
        .listen
        .parse()
        .map_err(|_| ConfigError("adapter.listen must be an IP address and port".into()))?;
    if !listen.ip().is_loopback() {
        return fail(
            "adapter.listen must be a loopback address; a public core port is unsupported",
        );
    }
    if listen.port() == 0 {
        return fail("adapter.listen needs a fixed port");
    }
    check_token("adapter.credential_profile", &raw.credential_profile)
        .map_err(|e| ConfigError(e.to_string()))?;
    if raw.wire_versions.is_empty() {
        return fail("adapter.wire_versions is empty");
    }
    let mut seen = BTreeSet::new();
    for v in &raw.wire_versions {
        if !WIRE_VERSIONS.contains(&v.as_str()) {
            return fail(format!(
                "adapter.wire_versions: {v:.16} is not supported; this build speaks {}",
                WIRE_VERSIONS.join(", ")
            ));
        }
        if !seen.insert(v) {
            return fail(format!("adapter.wire_versions: {v} is listed twice"));
        }
    }
    let ext = crate::adapter_ext::extensions(
        raw.client_fields,
        raw.ace_principals,
        raw.ban_check,
        raw.ban_check_fail_open,
        raw.quick_calls,
    )?;
    Ok(Adapter {
        listen,
        credential_profile: raw.credential_profile,
        wire_versions: raw.wire_versions,
        renew_credentials: raw.renew_credentials.unwrap_or(true),
        ext,
    })
}

/// A canonical decimal grade key: "0" to "255", no sign or leading zero.
fn grade_key(key: &str) -> Option<u32> {
    let canonical = !key.is_empty()
        && key.len() <= 3
        && key.bytes().all(|b| b.is_ascii_digit())
        && (key == "0" || !key.starts_with('0'));
    if !canonical {
        return None;
    }
    key.parse().ok().filter(|n| *n <= 255)
}

/// Validated `[groups]`: definitions, type rules, the policy and each
/// group's money keys.
type Groups = (
    BTreeMap<String, Group>,
    BTreeMap<String, GroupTypeConfig>,
    Policy,
    BTreeMap<String, crate::money_ext::RawGroupMoney>,
);

/// `[groups.types.<type>]`: type keys and their rules.
fn group_types(
    raw: BTreeMap<String, RawGroupType>,
) -> Result<BTreeMap<GroupType, TypeRules>, ConfigError> {
    if raw.len() > MAX_TYPES {
        return fail(format!("groups.types: at most {MAX_TYPES} types"));
    }
    let mut out = BTreeMap::new();
    for (key, t) in raw {
        let kind = GroupType::parse(&key).map_err(|e| ConfigError(format!("groups.types: {e}")))?;
        let max = t
            .max_memberships
            .unwrap_or(fsx_domain::groups::MAX_MEMBERSHIPS as i64);
        let rules = u32::try_from(max)
            .ok()
            .and_then(|m| TypeRules::new(m, t.primary.unwrap_or(true)).ok())
            .ok_or_else(|| {
                ConfigError(format!(
                    "groups.types.{kind}.max_memberships must be from 1 to 16"
                ))
            })?;
        out.insert(kind, rules);
    }
    Ok(out)
}

/// Validate `[groups.<id>]` tables: catalog-key IDs, labels, contiguous
/// grades from 0 and a manager threshold that names one of them, a type
/// that is `job` or configured, and default duty only for type `job`.
fn groups(raw: RawGroups, enabled: &[String]) -> Result<Groups, ConfigError> {
    let used = !raw.groups.is_empty() || !raw.types.is_empty();
    if used && !enabled.iter().any(|m| m == "groups") {
        return fail("groups: group definitions need module groups, which is not enabled");
    }
    let types = group_types(raw.types)?;
    let mut out = BTreeMap::new();
    let mut defs = Vec::new();
    let mut money = BTreeMap::new();
    for (key, g) in raw.groups {
        let id = GroupId::parse(&key).map_err(|e| ConfigError(format!("groups: {e}")))?;
        let label =
            Label::parse(&g.label).map_err(|e| ConfigError(format!("groups.{id}.label: {e}")))?;
        let manager = g
            .manager_min_grade
            .map(|n| {
                u32::try_from(n)
                    .ok()
                    .and_then(|n| Grade::new(n).ok())
                    .ok_or_else(|| {
                        ConfigError(format!(
                            "groups.{id}.manager_min_grade must be from 0 to 255"
                        ))
                    })
            })
            .transpose()?;
        let kind = match g.kind.as_deref() {
            None => GroupType::job(),
            Some(t) => {
                GroupType::parse(t).map_err(|e| ConfigError(format!("groups.{id}.type: {e}")))?
            }
        };
        if !kind.is_job() && !types.contains_key(&kind) {
            return fail(format!(
                "groups.{id}.type: {kind} is not configured; add [groups.types.{kind}]"
            ));
        }
        let default_duty = g.default_duty.unwrap_or(false);
        if default_duty && !kind.is_job() {
            return fail(format!(
                "groups.{id}.default_duty: duty belongs to the job, and this group's type is {kind}"
            ));
        }
        let mut grades = Vec::with_capacity(g.grades.len());
        let mut salaries = Vec::new();
        let mut off_duty = Vec::new();
        for (k, v) in &g.grades {
            let n = grade_key(k).ok_or_else(|| {
                ConfigError(format!(
                    "groups.{id}.grades: keys are grade numbers from \"0\" to \"255\""
                ))
            })?;
            let l = Label::parse(v.label())
                .map_err(|e| ConfigError(format!("groups.{id}.grades.{n}: {e}")))?;
            if let Some(salary) = v.salary() {
                salaries.push((n, salary.to_owned()));
            }
            if let Some(pay) = v.off_duty_pay() {
                off_duty.push((n, pay.to_owned()));
            }
            grades.push((n, l));
        }
        let def = GroupDef::new(id.clone(), label, manager, grades)
            .map_err(|e| ConfigError(format!("groups.{id}: {e}")))?
            .typed(kind.clone(), default_duty);
        money.insert(
            id.as_str().to_owned(),
            crate::money_ext::RawGroupMoney {
                account: g.account,
                account_min_grade: g.account_min_grade,
                manager_min_grade: def.manager_min_grade.map(Grade::get),
                salaries,
                off_duty,
                grades: def.grades().len(),
            },
        );
        out.insert(
            id.as_str().to_owned(),
            Group {
                label: def.label.as_str().to_owned(),
                manager_min_grade: def.manager_min_grade.map(Grade::get),
                grades: def.grades().iter().map(|l| l.as_str().to_owned()).collect(),
                kind: kind.as_str().to_owned(),
                default_duty,
            },
        );
        defs.push(def);
    }
    let type_config = types
        .iter()
        .map(|(k, r)| {
            (
                k.as_str().to_owned(),
                GroupTypeConfig {
                    max_memberships: u8::try_from(r.max_memberships()).unwrap_or(u8::MAX),
                    primary: r.primary,
                },
            )
        })
        .collect();
    let policy = Policy::new(defs)
        .map_err(|e| ConfigError(format!("groups: {e}")))?
        .with_types(types);
    Ok((out, type_config, policy, money))
}

fn resource(
    name: &str,
    raw: RawResource,
    enabled: &[String],
    groups: &BTreeMap<String, Group>,
) -> Result<Resource, ConfigError> {
    check_token("resource name", name).map_err(|e| ConfigError(format!("resources: {e}")))?;
    if name == fsx_storage::inventory::issue::OPERATOR {
        return fail(format!(
            "resources.{name}: the name is reserved for operator grants"
        ));
    }
    let on = |m: &str| enabled.iter().any(|e| e == m);
    let mut requires = BTreeSet::new();
    for m in &raw.requires {
        if modules::module(m).is_none() {
            return fail(format!("resources.{name}.requires: unknown module {m:.64}"));
        }
        if !on(m) {
            return fail(format!(
                "resources.{name} requires module {m}, which is not enabled"
            ));
        }
        if !requires.insert(m.clone()) {
            return fail(format!("resources.{name}.requires: {m} is listed twice"));
        }
    }
    let mut grants = BTreeSet::new();
    for g in &raw.grants {
        let Some(cap) = modules::capability(g) else {
            return fail(format!(
                "resources.{name}.grants: unknown capability {g:.64}"
            ));
        };
        if !on(cap.module) {
            return fail(format!(
                "resources.{name}.grants: {g} needs module {}, which is not enabled",
                cap.module
            ));
        }
        if !grants.insert(g.clone()) {
            return fail(format!("resources.{name}.grants: {g} is listed twice"));
        }
    }
    let durable = grants
        .iter()
        .filter(|g| modules::capability(g).is_some_and(|c| c.durable))
        .collect::<Vec<_>>();
    if let Some(first) = durable.first()
        && !RECEIPT_GRANTS.iter().all(|r| grants.contains(*r))
    {
        return fail(format!(
            "resources.{name}: durable grant {first} also needs operation.read and operation.resolve"
        ));
    }
    // Management requires an explicit group filter, and the filter means
    // nothing without the grant.
    let mut manage_groups = BTreeSet::new();
    match (grants.contains("groups.manage"), raw.manage_groups) {
        (true, None) => {
            return fail(format!(
                "resources.{name}: groups.manage needs manage_groups naming the groups it may manage"
            ));
        }
        (false, Some(_)) => {
            return fail(format!(
                "resources.{name}.manage_groups needs the groups.manage grant"
            ));
        }
        (_, None) => {}
        (true, Some(list)) => {
            if list.is_empty() {
                return fail(format!(
                    "resources.{name}.manage_groups is empty; name the groups it may manage"
                ));
            }
            for g in list {
                if !groups.contains_key(&g) {
                    return fail(format!(
                        "resources.{name}.manage_groups: {g:.48} is not a configured group"
                    ));
                }
                if !manage_groups.insert(g.clone()) {
                    return fail(format!(
                        "resources.{name}.manage_groups: {g} is listed twice"
                    ));
                }
            }
        }
    }
    let offers = offer_filter(name, &grants, raw.offers)?;
    let data_read = crate::identity_ext::data_read_filter(name, raw.data_read)?;
    let budgets = crate::items::budgets(name, raw.budgets, &grants)?;
    let stash_limit = match raw.stash_limit {
        None => fsx_domain::stashes::DEFAULT_STASH_LIMIT,
        Some(_) if !grants.contains("stash.manage") => {
            return fail(format!(
                "resources.{name}.stash_limit needs the stash.manage grant"
            ));
        }
        Some(n) => u32::try_from(n)
            .ok()
            .filter(|n| (1..=fsx_domain::stashes::MAX_STASH_LIMIT).contains(n))
            .ok_or_else(|| {
                ConfigError(format!(
                    "resources.{name}.stash_limit must be from 1 to {}",
                    fsx_domain::stashes::MAX_STASH_LIMIT
                ))
            })?,
    };
    Ok(Resource {
        requires,
        grants,
        manage_groups,
        offers,
        stashes: BTreeSet::new(),
        data_read,
        budgets,
        stash_limit,
    })
}

/// A shop resource names the offers it may use; the list means nothing
/// without a shop grant. `shop::config` resolves each name.
fn offer_filter(
    name: &str,
    grants: &BTreeSet<String>,
    raw: Option<Vec<String>>,
) -> Result<BTreeSet<String>, ConfigError> {
    let shop = grants.contains("shop.read") || grants.contains("shop.buy");
    let list = match (shop, raw) {
        (false, None) => return Ok(BTreeSet::new()),
        (false, Some(_)) => {
            return fail(format!(
                "resources.{name}.offers needs the shop.read or shop.buy grant"
            ));
        }
        (true, None) => Vec::new(),
        (true, Some(list)) => list,
    };
    if list.is_empty() {
        return fail(format!(
            "resources.{name}: shop grants need offers naming the offers it may use"
        ));
    }
    let mut offers = BTreeSet::new();
    for o in list {
        if !offers.insert(o.clone()) {
            return fail(format!("resources.{name}.offers: {o:.48} is listed twice"));
        }
    }
    Ok(offers)
}
