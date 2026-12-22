// SPDX-License-Identifier: GPL-3.0-only
//! The `resource_policy` file: generated `[resources.<name>]` tables read
//! together with the config file.

use super::{ConfigError, MAX_CONFIG_BYTES, RawResource, fail, native, read, toml_error};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The `resource_policy` file: `[resources.<name>]` tables and nothing else.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPolicy {
    #[serde(default)]
    resources: BTreeMap<String, RawResource>,
}

/// The `resource_policy` value of configuration text, if it sets one,
/// without validating the rest. `None` for text that is not TOML.
pub fn policy_key(text: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Key {
        resource_policy: Option<String>,
    }
    toml::from_str::<Key>(text).ok()?.resource_policy
}

/// The names of the `[resources.<name>]` tables in configuration text,
/// without validating anything else.
pub fn own_resource_names(text: &str) -> Result<BTreeSet<String>, ConfigError> {
    #[derive(Deserialize)]
    struct Names {
        #[serde(default)]
        resources: BTreeMap<String, toml::Value>,
    }
    let names: Names = toml::from_str(text).map_err(|e| toml_error(text, &e, "config", ""))?;
    Ok(names.resources.into_keys().collect())
}

/// Where `resource_policy = written` points, for a config in `base`.
pub fn policy_path(base: &Path, written: &str) -> PathBuf {
    native(&base.join(written))
}

/// The `[resources.<name>]` tables of a policy file, parsed but not yet
/// validated against the configuration. Any other table is refused.
pub(crate) fn policy_tables(text: &str) -> Result<BTreeMap<String, RawResource>, ConfigError> {
    let raw: RawPolicy = toml::from_str(text).map_err(|e| {
        let only = if e.message().trim().starts_with("unknown field") {
            "; the file holds only [resources.<name>] tables"
        } else {
            ""
        };
        toml_error(text, &e, "resource_policy", only)
    })?;
    Ok(raw.resources)
}

/// The resources of the config file and its `resource_policy` file as one
/// map, with the policy file's path and the names it contributed. A
/// missing policy file is refused: a typo or a lost file must not start a
/// world quietly without the access the owner approved.
#[allow(clippy::type_complexity)]
pub(super) fn merge_policy(
    mut own: BTreeMap<String, RawResource>,
    written: Option<&str>,
    base: &Path,
    given: Option<&str>,
) -> Result<
    (
        BTreeMap<String, RawResource>,
        Option<PathBuf>,
        BTreeSet<String>,
    ),
    ConfigError,
> {
    let path = match written {
        Some(w) if w.trim().is_empty() => return fail("resource_policy is empty; name the file"),
        Some(w) => Some(policy_path(base, w)),
        None => None,
    };
    let text = match (given, &path) {
        (Some(text), _) => {
            if text.len() as u64 > MAX_CONFIG_BYTES {
                return fail("resource_policy exceeds 64 KiB");
            }
            text.to_owned()
        }
        (None, None) => return Ok((own, None, BTreeSet::new())),
        (None, Some(path)) if !path.exists() => {
            return fail(format!(
                "resource_policy {} does not exist; create it with fsx-server resources sync \
                 --config FILE --resources DIR --apply, or remove the resource_policy line",
                path.display()
            ));
        }
        (None, Some(path)) => read(path, "resource_policy")?,
    };
    let mut names = BTreeSet::new();
    for (name, r) in policy_tables(&text)? {
        if own.contains_key(&name) {
            return fail(format!(
                "resources.{name:.64} is in both this file and the resource_policy file; \
                 keep it in one"
            ));
        }
        names.insert(name.clone());
        own.insert(name, r);
    }
    Ok((own, path, names))
}
