// SPDX-License-Identifier: GPL-3.0-only
//! `fsx-server resources sync`: compare the access each resource's
//! fxmanifest.lua declares with the approved policy file, and with `--apply`
//! write the file the owner approves.
//!
//! The configuration is validated as it stands first, as `check` would,
//! and each declared policy is validated as part of the configuration it
//! would join, so a refusal here is the refusal a start would give. The
//! command never edits the config file and never touches the world.

use crate::Failure;
use crate::config;
use crate::manifest;
use crate::policy_file::{self, Entry, Refusal};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: fsx-server resources sync --config FILE --resources DIR \
[--apply] [--only NAME]... [--prune]";
/// The name the docs and the starter use for the policy file.
const DEFAULT_POLICY: &str = "resources.approved.toml";
/// Category folders inside category folders, at most.
const MAX_DEPTH: usize = 8;
/// Resources under DIR, at most.
const MAX_RESOURCES: usize = 4096;
/// Directory entries read while scanning, at most.
const MAX_ENTRIES: usize = 100_000;
/// Skipped paths listed in the report, at most.
const MAX_SKIPPED: usize = 64;

pub(crate) fn command(args: &[String]) -> Result<Value, Failure> {
    match args.first().map(String::as_str) {
        Some("sync") => sync(&parse_args(&args[1..])?),
        _ => Err(Failure::Usage(USAGE.into())),
    }
}

#[derive(Debug)]
struct Args {
    config: PathBuf,
    resources: PathBuf,
    apply: bool,
    prune: bool,
    only: BTreeSet<String>,
}

fn parse_args(args: &[String]) -> Result<Args, Failure> {
    let usage = |m: &str| Failure::Usage(format!("{m}\n{USAGE}"));
    let (mut config, mut resources) = (None, None);
    let (mut apply, mut prune) = (false, false);
    let mut only = BTreeSet::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || {
            it.next()
                .ok_or_else(|| usage(&format!("{a} needs a value")))
        };
        match a.as_str() {
            "--config" | "--resources" => {
                let slot = if a == "--config" {
                    &mut config
                } else {
                    &mut resources
                };
                if slot.replace(PathBuf::from(value()?)).is_some() {
                    return Err(usage(&format!("{a} given twice")));
                }
            }
            "--only" => {
                only.insert(value()?.clone());
            }
            "--apply" => apply = true,
            "--prune" => prune = true,
            other => return Err(usage(&format!("unknown argument {other:.64}"))),
        }
    }
    if prune && !apply {
        return Err(usage(
            "--prune is for --apply; the plan already lists gone resources",
        ));
    }
    Ok(Args {
        config: config.ok_or_else(|| usage("--config is required"))?,
        resources: resources.ok_or_else(|| usage("--resources is required"))?,
        apply,
        prune,
        only,
    })
}

/// One `fxmanifest.lua` under DIR: where, and what it declares.
#[derive(Debug)]
struct Found {
    manifest: String,
    declared: Result<Option<Entry>, Refusal>,
}

#[derive(Debug, Default)]
struct Scan {
    found: BTreeMap<String, Vec<Found>>,
    skipped: Vec<Value>,
    resources: usize,
    entries: usize,
}

/// Walk DIR as FXServer does: a folder named `[...]` is a category and is
/// walked; any other folder holding an `fxmanifest.lua` is a resource of
/// that name. Links are never followed, and the walk is bounded.
fn scan(dir: &Path) -> Result<Scan, Failure> {
    if !dir.is_dir() {
        return Err(Failure::Usage(format!(
            "--resources {} is not a directory",
            dir.display()
        )));
    }
    let mut s = Scan::default();
    walk(dir, Path::new(""), 0, &mut s)?;
    Ok(s)
}

fn skip(s: &mut Scan, rel: &Path, reason: &str) {
    if s.skipped.len() < MAX_SKIPPED {
        s.skipped
            .push(json!({"path": config::native(rel).display().to_string(), "reason": reason}));
    }
}

fn walk(dir: &Path, rel: &Path, depth: usize, s: &mut Scan) -> Result<(), Failure> {
    let io = |e: std::io::Error| Failure::Runtime(format!("{}: {e}", dir.display()));
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(io)? {
        s.entries += 1;
        if s.entries > MAX_ENTRIES {
            return Err(Failure::Refused(format!(
                "more than {MAX_ENTRIES} entries under --resources; name the server's resources folder"
            )));
        }
        entries.push(entry.map_err(io)?);
    }
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(name) = entry.file_name().into_string() else {
            skip(s, &rel.join(entry.file_name()), "the name is not Unicode");
            continue;
        };
        let here = rel.join(&name);
        // DirEntry::file_type does not follow links (nor Windows junctions).
        let kind = entry.file_type().map_err(io)?;
        if kind.is_symlink() {
            skip(s, &here, "a link, never followed");
            continue;
        }
        if !kind.is_dir() {
            continue;
        }
        if name.starts_with('[') && name.ends_with(']') {
            if depth >= MAX_DEPTH {
                skip(s, &here, "categories nested too deep");
            } else {
                walk(&path, &here, depth + 1, s)?;
            }
            continue;
        }
        let file = path.join("fxmanifest.lua");
        match std::fs::symlink_metadata(&file) {
            Ok(m) if m.file_type().is_symlink() => {
                skip(s, &here.join("fxmanifest.lua"), "a link, never followed");
            }
            Ok(m) if m.is_file() => {
                s.resources += 1;
                if s.resources > MAX_RESOURCES {
                    return Err(Failure::Refused(format!(
                        "more than {MAX_RESOURCES} resources under --resources"
                    )));
                }
                let manifest = config::native(&here.join("fxmanifest.lua"))
                    .display()
                    .to_string();
                let declared = read_manifest(&file, m.len());
                s.found
                    .entry(name)
                    .or_default()
                    .push(Found { manifest, declared });
            }
            _ => {}
        }
    }
    Ok(())
}

fn read_manifest(file: &Path, len: u64) -> Result<Option<Entry>, Refusal> {
    let refuse = |reason: String| Refusal { line: None, reason };
    if len > manifest::MAX_BYTES {
        return Err(refuse("fxmanifest.lua is larger than 256 KiB".into()));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(file)
        .and_then(|f| {
            std::io::Read::read_to_end(
                &mut std::io::Read::take(f, manifest::MAX_BYTES + 1),
                &mut bytes,
            )
        })
        .map_err(|e| refuse(format!("fxmanifest.lua: {e}")))?;
    if bytes.len() as u64 > manifest::MAX_BYTES {
        return Err(refuse("fxmanifest.lua is larger than 256 KiB".into()));
    }
    // A manifest that never names fsx_ declares nothing; it is not lexed.
    if !bytes.windows(4).any(|w| w == b"fsx_") {
        return Ok(None);
    }
    let decls = manifest::declarations(&bytes).map_err(|e| Refusal {
        line: Some(e.line),
        reason: e.reason,
    })?;
    Entry::declared(&decls)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    New,
    Changed,
    Unchanged,
    Gone,
    OwnerManaged,
    Refused,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::New => "new",
            Status::Changed => "changed",
            Status::Unchanged => "unchanged",
            Status::Gone => "gone",
            Status::OwnerManaged => "owner-managed",
            Status::Refused => "refused",
        }
    }
}

/// One resource of the plan.
#[derive(Debug)]
struct Row {
    status: Status,
    manifest: Option<String>,
    /// The declared policy, with any receipt grants added.
    declared: Option<Entry>,
    receipt_grants: Vec<&'static str>,
    refusal: Option<Refusal>,
    gone_because: Option<&'static str>,
    /// Why the configuration now refuses an approved policy.
    invalid: Option<String>,
}

impl Row {
    fn new(status: Status, manifest: Option<String>) -> Row {
        Row {
            status,
            manifest,
            declared: None,
            receipt_grants: Vec::new(),
            refusal: None,
            gone_because: None,
            invalid: None,
        }
    }

    fn pending(&self) -> bool {
        matches!(self.status, Status::New | Status::Changed | Status::Gone)
    }

    fn json(&self, approved: Option<&Entry>) -> Value {
        let mut out = json!({"status": self.status.name()});
        if let Some(m) = &self.manifest {
            out["manifest"] = m.as_str().into();
        }
        match (self.status, &self.declared, approved) {
            (Status::New, Some(e), _) => out["policy"] = e.json(),
            (Status::Changed, Some(e), Some(a)) => {
                let (added, removed) = e.diff(a);
                out["added"] = added;
                out["removed"] = removed;
            }
            (Status::Gone, _, Some(a)) => out["policy"] = a.json(),
            _ => {}
        }
        if !self.receipt_grants.is_empty() && matches!(self.status, Status::New | Status::Changed) {
            out["receiptGrants"] = json!(self.receipt_grants);
            out["note"] =
                "a durable grant also needs operation.read and operation.resolve; sync adds them"
                    .into();
        }
        if let Some(r) = &self.refusal {
            out["reason"] = r.reason.as_str().into();
            if let Some(line) = r.line {
                out["line"] = line.into();
            }
            out["approved"] = approved.is_some().into();
        }
        if let Some(why) = self.gone_because {
            out["reason"] = why.into();
        }
        if let Some(why) = &self.invalid {
            out["invalid"] = why.as_str().into();
        }
        out
    }
}

/// The configuration a sync starts from.
struct World {
    main: String,
    base: PathBuf,
    policy_path: Option<PathBuf>,
    approved: BTreeMap<String, Entry>,
    owner: BTreeSet<String>,
}

impl World {
    /// Read the config file and its policy file, refusing what no sync can
    /// repair: a policy file that is not resource tables, or a resource in
    /// both files. The rest is checked with the declared policies (`plan`).
    fn read(config_file: &Path) -> Result<World, Failure> {
        let main = config::read(config_file, "config")?;
        let base = config::base_dir(config_file).to_path_buf();
        let policy_path = config::policy_key(&main).map(|w| config::policy_path(&base, &w));
        // A policy file not written yet is an empty policy here: --apply
        // writes it.
        let policy = match &policy_path {
            Some(p) if p.exists() => config::read(p, "resource_policy")?,
            _ => String::new(),
        };
        let approved: BTreeMap<String, Entry> = config::policy_tables(&policy)?
            .into_iter()
            .map(|(name, raw)| (name, Entry::from_raw(raw)))
            .collect();
        let owner = config::own_resource_names(&main)?;
        if let Some(name) = approved.keys().find(|n| owner.contains(*n)) {
            return Err(Failure::Config(format!(
                "resources.{name} is in both the config file and the resource_policy file; \
                 keep it in one"
            )));
        }
        Ok(World {
            main,
            base,
            policy_path,
            approved,
            owner,
        })
    }

    /// Validate `policy` as the policy file, with the config.
    fn check(&self, policy: &BTreeMap<String, Entry>) -> Result<(), config::ConfigError> {
        config::parse_with_policy(&self.main, &self.base, &policy_file::emit(policy)).map(|_| ())
    }
}

/// The resource a refusal names: `resources.<name>...`.
fn blamed(message: &str) -> Option<&str> {
    let rest = message.strip_prefix("resources.")?;
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .unwrap_or(rest.len());
    (end > 0).then(|| &rest[..end])
}

/// Classify every resource found under DIR or approved. Declared policies
/// are validated together, as the policy they would make with the approved
/// ones: a refusal that names a resource refuses that resource (its
/// approved policy, if any, stands in for it) and the rest are checked
/// again. A refusal that names none is the configuration's own, and stops
/// the sync.
fn plan(world: &World, scan: Scan) -> Result<BTreeMap<String, Row>, Failure> {
    let mut rows = BTreeMap::new();
    for (name, mut found) in scan.found {
        let first = found.first().map(|f| f.manifest.clone());
        if world.owner.contains(&name) {
            rows.insert(name, Row::new(Status::OwnerManaged, first));
            continue;
        }
        if found.len() > 1 {
            let places: Vec<_> = found.iter().map(|f| f.manifest.as_str()).collect();
            let row = Row {
                refusal: Some(Refusal {
                    line: None,
                    reason: format!("found more than once: {}", places.join(", ")),
                }),
                ..Row::new(Status::Refused, first)
            };
            rows.insert(name, row);
            continue;
        }
        let Some(f) = found.pop() else { continue };
        let row = match f.declared {
            Err(refusal) => Row {
                refusal: Some(refusal),
                ..Row::new(Status::Refused, Some(f.manifest))
            },
            Ok(None) if world.approved.contains_key(&name) => Row {
                gone_because: Some("its manifest declares no FSX access any more"),
                ..Row::new(Status::Gone, Some(f.manifest))
            },
            Ok(None) => continue,
            Ok(Some(mut e)) => {
                let receipt_grants = e.add_receipt_grants();
                Row {
                    declared: Some(e),
                    receipt_grants,
                    ..Row::new(Status::New, Some(f.manifest))
                }
            }
        };
        rows.insert(name, row);
    }
    let mut candidate = world.approved.clone();
    for (name, row) in &rows {
        if let Some(e) = &row.declared {
            candidate.insert(name.clone(), e.clone());
        }
    }
    let mut invalid = BTreeMap::new();
    while let Err(e) = world.check(&candidate) {
        let name = blamed(&e.0)
            .filter(|n| candidate.contains_key(*n))
            .map(str::to_owned);
        let Some(name) = name else {
            return Err(Failure::Config(format!(
                "the configuration is refused, as check would refuse it: {e}"
            )));
        };
        let declared = rows.get(&name).and_then(|r| r.declared.as_ref());
        match world.approved.get(&name) {
            Some(a) if declared.is_some() && !invalid.contains_key(&name) => {
                candidate.insert(name.clone(), a.clone());
            }
            _ => {
                candidate.remove(&name);
            }
        }
        invalid.entry(name).or_insert(e.0);
    }
    for (name, row) in &mut rows {
        let Some(e) = &row.declared else { continue };
        if let Some(reason) = invalid.get(name) {
            row.status = Status::Refused;
            row.refusal = Some(Refusal {
                line: None,
                reason: reason.clone(),
            });
            row.declared = None;
            continue;
        }
        row.status = match world.approved.get(name) {
            None => Status::New,
            Some(a) if a == e => Status::Unchanged,
            Some(_) => Status::Changed,
        };
    }
    for name in world.approved.keys() {
        let row = rows.entry(name.clone()).or_insert_with(|| Row {
            gone_because: Some("not found under --resources"),
            ..Row::new(Status::Gone, None)
        });
        // An approved policy the configuration refuses now: --apply writes
        // nothing until it is pruned or the configuration is fixed.
        if row.refusal.is_none()
            && let Some(reason) = invalid.get(name)
        {
            row.invalid = Some(reason.clone());
        }
    }
    for name in &world.owner {
        rows.entry(name.clone())
            .or_insert_with(|| Row::new(Status::OwnerManaged, None));
    }
    Ok(rows)
}

fn sync(args: &Args) -> Result<Value, Failure> {
    let world = World::read(&args.config)?;
    if args.apply && world.policy_path.is_none() {
        return Err(Failure::Refused(format!(
            "{} has no resource_policy key, and sync never edits it. Add this line \
             above its first [table], then run sync again: resource_policy = \"{DEFAULT_POLICY}\"",
            config::native(&args.config).display()
        )));
    }
    let scan = scan(&config::native(&args.resources))?;
    let skipped = scan.skipped.clone();
    let mut rows = plan(&world, scan)?;
    if let Some(unknown) = args.only.iter().find(|n| !rows.contains_key(*n)) {
        return Err(Failure::Usage(format!(
            "--only {unknown:.64}: no such resource declares access under --resources or is approved"
        )));
    }
    if !args.only.is_empty() {
        rows.retain(|name, _| args.only.contains(name));
    }
    let mut summary = BTreeMap::<&str, usize>::new();
    for row in rows.values() {
        *summary.entry(row.status.name()).or_default() += 1;
    }
    let mut out = json!({
        "ok": true,
        "resourcePolicy": world.policy_path.as_ref().map(|p| p.display().to_string()),
        "summary": summary,
        "resources": rows.iter().map(|(n, r)| (n.clone(), r.json(world.approved.get(n))))
            .collect::<serde_json::Map<_, _>>(),
        "skipped": skipped,
    });
    if args.apply {
        return apply(args, &world, &rows, out);
    }
    let pending = rows.values().any(Row::pending);
    out["pending"] = pending.into();
    out["next"] = match (pending, &world.policy_path) {
        (false, _) => "nothing to approve".into(),
        (true, Some(_)) => "review each change, then run again with --apply (add --prune to drop gone resources) and restart the core".into(),
        (true, None) => format!(
            "add resource_policy = \"{DEFAULT_POLICY}\" to the config above its first [table], then run again with --apply"
        )
        .into(),
    };
    if pending {
        return Err(Failure::Pending(out));
    }
    Ok(out)
}

fn apply(
    args: &Args,
    world: &World,
    rows: &BTreeMap<String, Row>,
    mut out: Value,
) -> Result<Value, Failure> {
    for name in &args.only {
        let row = &rows[name];
        match (row.status, &row.refusal) {
            (Status::Refused, Some(r)) => {
                return Err(Failure::Refused(format!(
                    "{name} cannot be approved: {}",
                    r.reason
                )));
            }
            (Status::OwnerManaged, _) => {
                return Err(Failure::Refused(format!(
                    "{name} is defined in the config file; edit it there"
                )));
            }
            _ => {}
        }
    }
    let mut next = world.approved.clone();
    let (mut applied, mut pruned) = (Vec::new(), Vec::new());
    for (name, row) in rows {
        match (row.status, &row.declared) {
            (Status::New | Status::Changed, Some(e)) => {
                next.insert(name.clone(), e.clone());
                applied.push(name.as_str());
            }
            (Status::Gone, _) if args.prune => {
                next.remove(name);
                pruned.push(name.as_str());
            }
            _ => {}
        }
    }
    let Some(path) = &world.policy_path else {
        return Err(Failure::Refused("no resource_policy key".into()));
    };
    out["applied"] = json!(applied);
    out["pruned"] = json!(pruned);
    if next == world.approved && path.exists() {
        out["written"] = Value::Null;
        out["next"] = "nothing to approve; the policy file is unchanged".into();
        return Ok(out);
    }
    world.check(&next).map_err(|e| {
        Failure::Refused(format!(
            "the policy this sync would write is refused, so nothing was written: {e}"
        ))
    })?;
    let backup = write_atomic(path, &policy_file::emit(&next))?;
    out["written"] = path.display().to_string().into();
    out["backup"] = backup.map(|b| b.display().to_string()).into();
    out["next"] =
        "restart the core for the new policy to take effect: its configuration is fixed for the life of a process"
            .into();
    crate::log::event(
        "resources.synced",
        json!({"applied": applied.len(), "pruned": pruned.len()}),
    );
    Ok(out)
}

/// Replace `path` with `text` atomically: write a temporary file beside
/// it, flush it to disk, keep the previous file as `<name>.bak`, then
/// rename. Returns the backup's path when there was a previous file.
fn write_atomic(path: &Path, text: &str) -> Result<Option<PathBuf>, Failure> {
    let fail = |what: &str, e: std::io::Error| {
        Failure::Runtime(format!("resource_policy {}: {what}: {e}", path.display()))
    };
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return Err(Failure::Refused(format!(
            "resource_policy {} is not a file path",
            path.display()
        )));
    };
    // A bare file name has an empty parent: the current folder.
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    if !dir.is_dir() {
        return Err(Failure::Refused(format!(
            "resource_policy {}: the folder {} does not exist",
            path.display(),
            dir.display()
        )));
    }
    let tmp = dir.join(format!(".{name}.tmp"));
    let mut f = std::fs::File::create(&tmp).map_err(|e| fail("temporary file", e))?;
    f.write_all(text.as_bytes())
        .and_then(|()| f.sync_all())
        .map_err(|e| fail("temporary file", e))?;
    drop(f);
    let backup = if path.exists() {
        let bak = dir.join(format!("{name}.bak"));
        std::fs::copy(path, &bak)
            // Windows flushes only a handle opened for writing.
            .and_then(|_| std::fs::File::options().write(true).open(&bak)?.sync_all())
            .map_err(|e| fail("backup", e))?;
        Some(bak)
    } else {
        None
    };
    std::fs::rename(&tmp, path).map_err(|e| fail("rename", e))?;
    // The rename itself is durable once the folder is flushed (Unix).
    #[cfg(unix)]
    std::fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| fail("folder sync", e))?;
    Ok(backup)
}
