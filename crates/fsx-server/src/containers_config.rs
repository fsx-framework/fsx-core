// SPDX-License-Identifier: GPL-3.0-only
//! `[inventory.drops]`, `[stashes.<id>]` and the per-resource `stashes`
//! filter, and the stash definitions seeded with the item catalog at `init`,
//! `migrate --apply` and `serve`.
//!
//! Like every setting, a refusal names the key and the rule, never the
//! rejected value. Positions are kept in whole centimetres, the form the
//! world stores and the configuration digest covers.

use crate::config::{ConfigError, Resource};
use fsx_domain::containers::{
    Centimetres, DEFAULT_RADIUS_CM, DROP_LIFETIME_MINUTES, DROP_MASS_G, DROP_SLOTS, DropSettings,
    MAX_RADIUS_CM, MIN_RADIUS_CM, StashDef, StashId, StashOwner,
};
use fsx_domain::group_policy::Policy;
use fsx_domain::groups::{Grade, GroupId};
use fsx_domain::inventory::{ContainerLimits, Label};
use fsx_domain::shop::Requirement;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

fn fail<T>(msg: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(msg.into()))
}

/// `[inventory.drops]`: every key optional.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawDrops {
    slot_limit: Option<u32>,
    mass_limit_g: Option<u32>,
    lifetime_minutes: Option<u32>,
    clear_on_restart: Option<bool>,
}

/// `[stashes.<id>]`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawStash {
    label: String,
    slot_limit: u32,
    mass_limit_g: u32,
    owner: String,
    group: Option<String>,
    min_grade: Option<i64>,
    on_duty: Option<bool>,
    position: Option<Vec<f64>>,
    radius: Option<f64>,
}

/// The effective drop settings.
#[derive(Clone, Debug, Serialize)]
pub struct DropsConfig {
    pub slot_limit: u32,
    pub mass_limit_g: u32,
    pub lifetime_minutes: u32,
    pub clear_on_restart: bool,
    #[serde(skip)]
    pub settings: DropSettings,
}

/// One effective stash.
#[derive(Clone, Debug, Serialize)]
pub struct StashConfig {
    pub label: String,
    pub slot_limit: u32,
    pub mass_limit_g: u32,
    pub owner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_grade: Option<u8>,
    pub on_duty: bool,
    /// Whole centimetres, published only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<[i32; 3]>,
    pub radius_cm: u32,
    #[serde(skip)]
    pub def: StashDef,
}

/// Validate `[inventory.drops]`, filling in the defaults.
pub(crate) fn drops(raw: Option<RawDrops>) -> Result<Option<DropsConfig>, ConfigError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let slot_limit = raw.slot_limit.unwrap_or(DROP_SLOTS);
    let mass_limit_g = raw.mass_limit_g.unwrap_or(DROP_MASS_G);
    let limits = ContainerLimits::new(slot_limit, mass_limit_g)
        .map_err(|e| ConfigError(format!("inventory.drops: {e}")))?;
    let lifetime_minutes = raw.lifetime_minutes.unwrap_or(DROP_LIFETIME_MINUTES);
    let clear_on_restart = raw.clear_on_restart.unwrap_or(true);
    let settings = DropSettings::new(limits, lifetime_minutes, clear_on_restart)
        .map_err(|e| ConfigError(format!("inventory.drops: {e}")))?;
    Ok(Some(DropsConfig {
        slot_limit,
        mass_limit_g,
        lifetime_minutes,
        clear_on_restart,
        settings,
    }))
}

/// The optional group policy of a stash, with the meaning it has for an
/// offer.
fn requirement(
    id: &StashId,
    raw: &RawStash,
    enabled: &[String],
    policy: &Policy,
) -> Result<Option<Requirement>, ConfigError> {
    let Some(group) = &raw.group else {
        if raw.min_grade.is_some() || raw.on_duty.is_some() {
            return fail(format!("stashes.{id}.min_grade and on_duty need a group"));
        }
        return Ok(None);
    };
    if !enabled.iter().any(|m| m == "groups") {
        return fail(format!(
            "stashes.{id}.group needs module groups, which is not enabled"
        ));
    }
    let group =
        GroupId::parse(group).map_err(|e| ConfigError(format!("stashes.{id}.group: {e}")))?;
    let Some(def) = policy.get(&group) else {
        return fail(format!(
            "stashes.{id}.group: {group} is not a configured group"
        ));
    };
    let min_grade = u32::try_from(raw.min_grade.unwrap_or(0))
        .ok()
        .and_then(|n| Grade::new(n).ok())
        .filter(|g| def.defines(*g))
        .ok_or_else(|| {
            ConfigError(format!(
                "stashes.{id}.min_grade must be a grade of group {group}"
            ))
        })?;
    Ok(Some(Requirement {
        group,
        min_grade,
        on_duty: raw.on_duty.unwrap_or(false),
    }))
}

/// Validate `[stashes.<id>]` tables against the enabled modules and the
/// configured groups.
pub(crate) fn stashes(
    raw: BTreeMap<String, RawStash>,
    enabled: &[String],
    policy: &Policy,
) -> Result<BTreeMap<String, StashConfig>, ConfigError> {
    if !raw.is_empty() && !enabled.iter().any(|m| m == "inventory") {
        return fail("stashes need module inventory, which is not enabled");
    }
    let mut out = BTreeMap::new();
    for (key, r) in raw {
        // An invalid key is not echoed: only the reason is reported.
        let id = StashId::parse(&key).map_err(|e| ConfigError(format!("stashes: {e}")))?;
        let label =
            Label::parse(&r.label).map_err(|e| ConfigError(format!("stashes.{id}.label: {e}")))?;
        let limits = ContainerLimits::new(r.slot_limit, r.mass_limit_g)
            .map_err(|e| ConfigError(format!("stashes.{id}: {e}")))?;
        let Some(owner) = StashOwner::parse(&r.owner) else {
            return fail(format!(
                "stashes.{id}.owner must be \"shared\" or \"character\""
            ));
        };
        let requirement = requirement(&id, &r, enabled, policy)?;
        let position = match &r.position {
            None => None,
            Some(p) if p.len() == 3 => {
                let mut cm = [0i32; 3];
                for (slot, metres) in cm.iter_mut().zip(p) {
                    *slot = Centimetres::from_metres(*metres)
                        .map_err(|_| {
                            ConfigError(format!(
                                "stashes.{id}.position: each of x, y and z is a number of metres within 20000"
                            ))
                        })?
                        .get();
                }
                Some(cm)
            }
            Some(_) => {
                return fail(format!(
                    "stashes.{id}.position must hold 3 numbers: x, y and z in metres"
                ));
            }
        };
        let radius_cm = match r.radius {
            None => DEFAULT_RADIUS_CM,
            Some(_) if position.is_none() => {
                return fail(format!(
                    "stashes.{id}.radius needs position: it is published with it"
                ));
            }
            Some(m) => Centimetres::from_metres(m)
                .ok()
                .and_then(|c| u32::try_from(c.get()).ok())
                .filter(|c| (MIN_RADIUS_CM..=MAX_RADIUS_CM).contains(c))
                .ok_or_else(|| {
                    ConfigError(format!("stashes.{id}.radius must be from 0.5 to 50 metres"))
                })?,
        };
        out.insert(
            key,
            StashConfig {
                label: r.label.clone(),
                slot_limit: r.slot_limit,
                mass_limit_g: r.mass_limit_g,
                owner: owner.as_str().to_owned(),
                group: requirement.as_ref().map(|q| q.group.to_string()),
                min_grade: requirement.as_ref().map(|q| q.min_grade.get()),
                on_duty: requirement.as_ref().is_some_and(|q| q.on_duty),
                position,
                radius_cm,
                def: StashDef {
                    id,
                    label,
                    limits,
                    owner,
                    requirement,
                },
            },
        );
    }
    Ok(out)
}

/// A resource's `stashes`: only with `inventory.transfer`, configured
/// stashes, none twice. Omitted means none.
pub(crate) fn stash_filter(
    name: &str,
    resource: &Resource,
    raw: Option<Vec<String>>,
    stashes: &BTreeMap<String, StashConfig>,
) -> Result<BTreeSet<String>, ConfigError> {
    let Some(list) = raw else {
        return Ok(BTreeSet::new());
    };
    if !resource.grants.contains("inventory.transfer") {
        return fail(format!(
            "resources.{name}.stashes needs the inventory.transfer grant"
        ));
    }
    if list.is_empty() {
        return fail(format!(
            "resources.{name}.stashes is empty; name the stashes it may open, or omit it"
        ));
    }
    let mut out = BTreeSet::new();
    for s in list {
        // `@<resource>`: every runtime stash that resource defines.
        let runtime = s
            .strip_prefix('@')
            .is_some_and(|r| fsx_types::ResourceName::parse(r).is_ok());
        if !runtime && !stashes.contains_key(&s) {
            return fail(format!(
                "resources.{name}.stashes: {s:.48} is not a configured stash or @<resource>"
            ));
        }
        if !out.insert(s.clone()) {
            return fail(format!("resources.{name}.stashes: {s} is listed twice"));
        }
    }
    Ok(out)
}

/// The validated definitions, in ID order.
pub(crate) fn defs(stashes: &BTreeMap<String, StashConfig>) -> Vec<StashDef> {
    stashes.values().map(|s| s.def.clone()).collect()
}
