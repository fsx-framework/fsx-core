// SPDX-License-Identifier: GPL-3.0-only
//! `fsx-server`: the FSX core executable and its operator commands.
//!
//! Every command selects an explicit world config, prints one JSON result on
//! standard output and exits 0 on success, 1 on a runtime failure a
//! supervisor may retry, or 2 when the operator must change something.
//! `resources sync` also exits 3 when its plan has changes to approve.
//! Log events go to standard error, one JSON object per line. Offline
//! writes take the same exclusive world lock as the service. `help` and
//! `--help` print the usage text instead and exit 0.

mod accounts;
mod adapter_ext;
mod advisories;
mod audit;
mod calls;
mod characters;
mod config;
mod container_items;
mod containers;
mod containers_config;
mod credentials;
mod economy;
mod groups_admin;
mod groups_ext;
mod identity_admin;
mod identity_ext;
mod ids;
mod inventory;
mod items;
mod link;
mod log;
mod maintenance;
mod manifest;
mod methods;
mod modules;
mod money_any;
mod money_ext;
mod needs;
mod policy_file;
mod renewal;
mod resources_sync;
mod serve;
mod shop;
mod stashes_ext;
mod status;
mod stop;
mod tls;
mod vehicles;
mod vehicles_any;
mod wire;
mod world_data;

use config::Config;
use fsx_storage::migrate;
use fsx_storage::{Access, StorageError, WorldLock};
use fsx_types::{EraId, OperatorName, WorldId};
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

const USAGE: &str = "usage:
  fsx-server help                          (or --help: this text)
  fsx-server version
  fsx-server check --config FILE [--server-cfg PATH]   (PATH: FXServer server.cfg, for security advisories)
  fsx-server init --config FILE
  fsx-server provision --config FILE
  fsx-server credentials rotate --config FILE   (core stopped)
  fsx-server migrate --config FILE (--plan | --apply)
  fsx-server status --config FILE [--backups DIR]
  fsx-server backup --config FILE [--to DIR] [--verify]
  fsx-server verify-backup --config FILE --file BACKUP
  fsx-server restore --config FILE --file BACKUP --staging EMPTY_DIR
  fsx-server serve --config FILE
  fsx-server characters list --config FILE [--account ID]   (read-only: character IDs, account slots)
  fsx-server characters restore --config FILE --character ID --operator NAME
  fsx-server characters rename --config FILE --character ID --name TEXT [--first TEXT --last TEXT] --reason TEXT --operator NAME
  fsx-server characters delete --config FILE --character ID --force --reason TEXT --operator NAME
  fsx-server accounts slots --config FILE --account ID --slots N --reason TEXT --operator NAME
  fsx-server bans list --config FILE [--active]
  fsx-server bans add --config FILE (--character ID | --account ID) --reason TEXT [--duration MIN] --operator NAME
  fsx-server bans remove --config FILE --ban ID --reason TEXT --operator NAME
  fsx-server groups grant --config FILE --character ID --group ID --grade N --reason TEXT --operator NAME
  fsx-server stop --config FILE            (Windows: waits for the drain; elsewhere send SIGTERM)
  fsx-server money open --config FILE (--character ID | --merchant ID) --amount N --reason TEXT --operator NAME
  fsx-server inventory issue --config FILE --character ID --item ID --quantity N --reason TEXT --operator NAME
  fsx-server inventory reconcile --config FILE
  fsx-server shop stock --config FILE --merchant ID --item ID --quantity N --reason TEXT --operator NAME
  fsx-server vehicles give --config FILE --character ID --model M --reason TEXT --operator NAME
  fsx-server reconcile --config FILE
  fsx-server era rotate --config FILE
  fsx-server era prune --config FILE --era ID --backup FILE
  fsx-server resources sync --config FILE --resources DIR [--apply] [--only NAME]... [--prune]";

/// Why a command failed, and so its exit status.
#[derive(Debug)]
enum Failure {
    Usage(String),
    Config(String),
    Refused(String),
    Runtime(String),
    /// A check ran and found problems the operator must investigate. The
    /// value is the full machine-readable report, with `ok` false.
    Report(Value),
    /// A plan ran and found changes for the operator to approve
    /// (`resources sync`, exit 3). The value is the full plan.
    Pending(Value),
}

impl Failure {
    fn exit(&self) -> u8 {
        match self {
            Failure::Runtime(_) => 1,
            Failure::Usage(_) | Failure::Config(_) | Failure::Refused(_) | Failure::Report(_) => 2,
            Failure::Pending(_) => 3,
        }
    }

    fn json(&self) -> Value {
        let (kind, message) = match self {
            Failure::Usage(m) => ("usage", m),
            Failure::Config(m) => ("config", m),
            Failure::Refused(m) => ("refused", m),
            Failure::Runtime(m) => ("failed", m),
            Failure::Report(v) | Failure::Pending(v) => return v.clone(),
        };
        json!({"ok": false, "error": {"kind": kind, "message": message}})
    }
}

impl From<StorageError> for Failure {
    fn from(e: StorageError) -> Self {
        match e {
            StorageError::Refused(m) => Failure::Refused(m),
            StorageError::Failed(m) => Failure::Runtime(m),
        }
    }
}

impl From<config::ConfigError> for Failure {
    fn from(e: config::ConfigError) -> Self {
        Failure::Config(e.0)
    }
}

/// `help`: what the commands are and how they answer.
const HELP: &str = "fsx-server: the FSX core service and its operator commands.
docs/operations.md walks through them; docs/configuration.md lists every config key.

Each command prints one JSON result on standard output and exits 0 on success,
1 on a runtime failure worth a bounded retry, or 2 when the operator must change
something; `resources sync` exits 3 when its plan has changes to approve. Log
events go to standard error, one JSON object per line.
";

fn main() -> ExitCode {
    arm_abort();
    // args_os: a non-Unicode argument is a usage error, not a panic.
    let args: Result<Vec<String>, _> = std::env::args_os()
        .skip(1)
        .map(|a| a.into_string())
        .collect();
    if let Ok(args) = &args
        && (args.first().is_some_and(|a| a == "help") || args.iter().any(|a| a == "--help"))
    {
        let mut stdout = std::io::stdout().lock();
        return match write!(stdout, "{HELP}\n{USAGE}\n") {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::from(1),
        };
    }
    let result = match args {
        Ok(args) => run(&args),
        Err(_) => Err(Failure::Usage("arguments must be valid Unicode".into())),
    };
    let (out, code) = match &result {
        Ok(value) => (value.clone(), 0),
        Err(f) => {
            if !matches!(f, Failure::Pending(_)) {
                log::event("command.failed", json!({"exit": f.exit()}));
            }
            (f.json(), f.exit())
        }
    };
    let mut stdout = std::io::stdout().lock();
    if writeln!(stdout, "{out}").is_err() {
        return ExitCode::from(1);
    }
    ExitCode::from(code)
}

fn run(args: &[String]) -> Result<Value, Failure> {
    let command = args.first().map(String::as_str).unwrap_or_default();
    match command {
        "version" => Ok(version()),
        "check" => {
            let (cfg, flags) = load(&args[1..], &["--server-cfg"])?;
            check(&cfg, flag(&flags, "--server-cfg").map(Path::new))
        }
        "status" => {
            let (cfg, flags) = load(&args[1..], &["--backups"])?;
            status::report(&cfg, &flags)
        }
        "init" => init(&load(&args[1..], &[])?.0),
        "provision" => {
            let (cfg, _) = load(&args[1..], &[])?;
            let mut out = credentials::provision(&cfg, credentials::DEFAULT_DAYS)
                .map_err(Failure::Refused)?;
            out["ok"] = true.into();
            Ok(out)
        }
        "credentials" => match args.get(1).map(String::as_str) {
            Some("rotate") => credentials_rotate(&load(&args[2..], &[])?.0),
            _ => Err(Failure::Usage(format!(
                "credentials needs a subcommand: rotate\n{USAGE}"
            ))),
        },
        "serve" => {
            let (cfg, _) = load(&args[1..], &[])?;
            match serve::run(cfg) {
                Ok(()) => Ok(json!({"ok": true, "stopped": "clean"})),
                Err(serve::Failure::Config(m)) => Err(Failure::Refused(m)),
                Err(serve::Failure::Runtime(m)) => Err(Failure::Runtime(m)),
            }
        }
        "backup" | "verify-backup" | "restore" => {
            let (cfg, flags) = load(&args[1..], &["--to", "--file", "--staging", "--verify"])?;
            backups(command, &cfg, &flags)
        }
        "stop" => {
            let (cfg, _) = load(&args[1..], &[])?;
            stop_command(&cfg)
        }
        "money" => match args.get(1).map(String::as_str) {
            Some("open") => {
                let (cfg, flags) = load(
                    &args[2..],
                    &[
                        "--character",
                        "--merchant",
                        "--amount",
                        "--reason",
                        "--operator",
                    ],
                )?;
                economy::open_command(&cfg, &flags)
            }
            _ => Err(Failure::Usage(USAGE.into())),
        },
        "reconcile" => maintenance::reconcile(&load(&args[1..], &[])?.0),
        "era" => match args.get(1).map(String::as_str) {
            Some("rotate") => maintenance::era_rotate(&load(&args[2..], &[])?.0),
            Some("prune") => {
                let (cfg, flags) = load(&args[2..], &["--era", "--backup"])?;
                maintenance::era_prune(&cfg, &flags)
            }
            _ => Err(Failure::Usage(USAGE.into())),
        },
        "groups" => groups_admin::command(&args[1..]),
        "characters" => characters::command(&args[1..]),
        "bans" => identity_ext::bans_cli(&args[1..]),
        "accounts" => identity_admin::accounts_cli(&args[1..]),
        "inventory" => inventory::cli(&args[1..]),
        "shop" => shop::cli(&args[1..]),
        "vehicles" => vehicles::cli(&args[1..]),
        "resources" => resources_sync::command(&args[1..]),
        "migrate" => {
            let (cfg, flags) = load(&args[1..], &["--plan", "--apply"])?;
            match flags.as_slice() {
                [f] if f == "--plan" => migrate_plan(&cfg),
                [f] if f == "--apply" => migrate_apply(&cfg),
                _ => Err(Failure::Usage(format!(
                    "migrate needs exactly one of --plan or --apply\n{USAGE}"
                ))),
            }
        }
        _ => Err(Failure::Usage(USAGE.into())),
    }
}

/// Parse `--config FILE` plus any of `allowed` flags, then load the config.
fn load(args: &[String], allowed: &[&str]) -> Result<(Config, Vec<String>), Failure> {
    let mut path: Option<PathBuf> = None;
    let mut flags = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--config" => {
                let value = it
                    .next()
                    .ok_or_else(|| Failure::Usage(format!("--config needs a file\n{USAGE}")))?;
                if path.replace(PathBuf::from(value)).is_some() {
                    return Err(Failure::Usage("--config given twice".into()));
                }
            }
            f if allowed.contains(&f) && VALUED.contains(&f) => {
                let value = it
                    .next()
                    .ok_or_else(|| Failure::Usage(format!("{f} needs a value\n{USAGE}")))?;
                flags.push(format!("{f}={value}"));
            }
            f if allowed.contains(&f) => flags.push(f.to_owned()),
            other => {
                return Err(Failure::Usage(format!(
                    "unknown argument {other:.64}\n{USAGE}"
                )));
            }
        }
    }
    let path = path.ok_or_else(|| Failure::Usage(format!("--config is required\n{USAGE}")))?;
    Ok((config::load(&path)?, flags))
}

/// `credentials rotate`: replace the credential profile while no core serves
/// the world. The world lock is the proof that the core is stopped; a running
/// core keeps the trust it loaded.
fn credentials_rotate(cfg: &Config) -> Result<Value, Failure> {
    let _lock = WorldLock::acquire_within(&cfg.storage.path, LOCK_WAIT).map_err(|e| match e {
        StorageError::Refused(m) => Failure::Refused(format!(
            "stop the core before rotating its credentials: {m}"
        )),
        StorageError::Failed(m) => Failure::Runtime(m),
    })?;
    let mut out = credentials::rotate(cfg, credentials::DEFAULT_DAYS).map_err(Failure::Refused)?;
    log::event(
        "credentials.rotated",
        json!({"profile": cfg.adapter.credential_profile, "days": out["days"]}),
    );
    out["ok"] = true.into();
    out["next"] = "deliver adapter/adapter.cfg to the FXServer host, start the core, then restart FXServer; the retired adapter credential is refused".into();
    Ok(out)
}

/// Ask the core to stop, then wait until it has exited (`stop::wait`).
#[cfg(windows)]
fn stop_command(cfg: &Config) -> Result<Value, Failure> {
    match stop::windows::request(cfg)
        .map_err(Failure::Runtime)?
        .as_str()
    {
        "ok" => stop::wait(&cfg.storage.path, stop::budget(cfg)),
        _ => Err(Failure::Refused("stop request denied".into())),
    }
}

#[cfg(not(windows))]
fn stop_command(_: &Config) -> Result<Value, Failure> {
    Err(Failure::Usage(
        "stop is for Windows; send SIGTERM to the core elsewhere".into(),
    ))
}

/// Flags that take a value; `load` returns them as `--flag=value`.
const VALUED: [&str; 24] = [
    "--server-cfg",
    "--name",
    "--first",
    "--last",
    "--slots",
    "--operator",
    "--model",
    "--backups",
    "--era",
    "--backup",
    "--to",
    "--file",
    "--staging",
    "--character",
    "--account",
    "--ban",
    "--duration",
    "--amount",
    "--group",
    "--grade",
    "--item",
    "--quantity",
    "--reason",
    "--merchant",
];

fn flag<'a>(flags: &'a [String], name: &str) -> Option<&'a str> {
    flags
        .iter()
        .find_map(|f| f.strip_prefix(name).and_then(|rest| rest.strip_prefix('=')))
}

/// `--operator NAME`, required by every offline grant (`money open`,
/// `groups grant`, `inventory issue`, `shop stock`) and recorded in its
/// audit event. A short handle, never free text; never part of a grant key.
fn operator(flags: &[String]) -> Result<OperatorName, Failure> {
    let given = flags
        .iter()
        .filter(|f| f.starts_with("--operator="))
        .count();
    let name = match (given, flag(flags, "--operator")) {
        (1, Some(name)) => name,
        (0, _) => {
            return Err(Failure::Usage(format!(
                "--operator NAME is required: the handle of the person running this grant\n{USAGE}"
            )));
        }
        _ => return Err(Failure::Usage("--operator given twice".into())),
    };
    OperatorName::parse(name).map_err(|_| {
        Failure::Usage(
            "--operator must be a short handle: 1–32 lowercase letters, digits, '.', '_' or '-', \
             starting with a letter and ending with a letter or digit"
                .into(),
        )
    })
}

fn manifest_json(m: &fsx_storage::backup::Manifest) -> Value {
    serde_json::from_str(&m.to_json()).unwrap_or(Value::Null)
}

/// Leave the record `status` reads. The verification itself passed, so a
/// record that cannot be written is logged, never fatal.
fn record_verified(file: &Path, m: &fsx_storage::backup::Manifest) {
    if let Err(e) = fsx_storage::backup::record_verified(file, m, unix_now()) {
        log::event("backup.unrecorded", json!({"error": e.message()}));
    }
}

/// `backup`, `verify-backup` and `restore --staging`.
fn backups(command: &str, cfg: &Config, flags: &[String]) -> Result<Value, Failure> {
    use fsx_storage::backup;
    if command != "backup" && flags.iter().any(|f| f == "--verify") {
        return Err(Failure::Usage(format!("--verify is for backup\n{USAGE}")));
    }
    match command {
        "backup" => {
            let dir = flag(flags, "--to")
                .map(|d| config::native(Path::new(d)))
                .unwrap_or_else(|| cfg.dir.join("backups"));
            std::fs::create_dir_all(&dir)
                .map_err(|e| Failure::Runtime(format!("backup directory: {e}")))?;
            let (file, m) =
                backup::backup_into(&cfg.storage.path, &cfg.world, &dir, unix_now_ms())?;
            log::event("backup.created", json!({"lastSequence": m.last_sequence}));
            let mut out = json!({"ok": true, "file": file.display().to_string(), "manifest": manifest_json(&m)});
            // --verify: check the written image as verify-backup would, so a
            // scheduled backup proves more than a successful start.
            if flags.iter().any(|f| f == "--verify") {
                record_verified(&file, &backup::verify(&file, &cfg.world)?);
                out["verified"] = true.into();
            }
            Ok(out)
        }
        "verify-backup" => {
            let file = flag(flags, "--file")
                .ok_or_else(|| Failure::Usage(format!("--file is required\n{USAGE}")))?;
            let m = backup::verify(Path::new(file), &cfg.world)?;
            record_verified(Path::new(file), &m);
            Ok(json!({"ok": true, "verified": file, "manifest": manifest_json(&m)}))
        }
        _ => {
            let file = flag(flags, "--file")
                .ok_or_else(|| Failure::Usage(format!("--file is required\n{USAGE}")))?;
            let staging = flag(flags, "--staging").ok_or_else(|| {
                Failure::Usage(format!(
                    "restore writes only to --staging EMPTY_DIR\n{USAGE}"
                ))
            })?;
            let name = cfg
                .storage
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("world.sqlite3")
                .to_owned();
            let era = new_era()?;
            let r = backup::restore_staging(
                Path::new(file),
                &cfg.world,
                &config::native(Path::new(staging)),
                &name,
                &era,
                unix_now_ms(),
            )?;
            log::event(
                "world.restored",
                json!({"lastSequence": r.manifest.last_sequence, "schema": r.info.schema,
                       "migratedFrom": r.upgraded.as_ref().map(|u| u.from)}),
            );
            Ok(json!({
                "ok": true,
                "restored": r.path.display().to_string(),
                "manifest": manifest_json(&r.manifest),
                "schema": r.info.schema,
                "migrated": r.upgraded.as_ref().map(|u| json!({
                    "from": u.from,
                    "applied": u.applied,
                    "snapshot": u.snapshot.display().to_string(),
                })),
                "newEra": era.as_str(),
                "next": "point storage.path at the restored file, run check, then serve",
            }))
        }
    }
}

fn version() -> Value {
    json!({
        "ok": true,
        "fsxServer": env!("CARGO_PKG_VERSION"),
        "sqlite": rusqlite_version(),
        "schemaHead": migrate::head(),
        "configVersion": config::CONFIG_VERSION,
        "wireVersions": config::WIRE_VERSIONS,
        // The migration catalog compiled into this build, for the package
        // manifest and for comparing a world's history.
        "migrations": migrate::CATALOG.iter().map(|m| json!({
            "version": m.version, "name": m.name, "checksum": m.checksum(),
        })).collect::<Vec<_>>(),
    })
}

/// The SQLite library actually linked, as reported at run time.
fn rusqlite_version() -> String {
    fsx_storage::rusqlite::version().to_owned()
}

fn summary(cfg: &Config) -> Value {
    let mut out = json!({
        "world": cfg.world.as_str(),
        "configDigest": cfg.digest(),
        "modules": cfg.modules,
        "resources": cfg.resources.iter().map(|(name, r)| (name.clone(), json!({
            "requires": r.requires, "grants": r.grants,
        }))).collect::<serde_json::Map<_, _>>(),
    });
    // With a resource_policy file, each resource names the file its table
    // came from: `config` or `resource_policy`.
    if let Some(path) = &cfg.policy_path {
        out["resourcePolicy"] = path.display().to_string().into();
        for (name, r) in out["resources"].as_object_mut().into_iter().flatten() {
            let from = if cfg.policy_resources.contains(name) {
                "resource_policy"
            } else {
                "config"
            };
            r["from"] = from.into();
        }
    }
    out
}

/// Validate config, ownership and schema without writing to the world.
fn check(cfg: &Config, server_cfg: Option<&Path>) -> Result<Value, Failure> {
    let db = &cfg.storage.path;
    if !db.exists() {
        fsx_storage::backup::refuse_incomplete_restore(db)?;
        return Err(Failure::Refused(format!(
            "world database {} does not exist; run init",
            db.display()
        )));
    }
    let owned = WorldLock::is_held(db)?;
    let conn = fsx_storage::open(db, Access::ReadOnly)?;
    let plan = migrate::plan(&conn)?;
    if !plan.is_current() {
        return Err(Failure::Refused(format!(
            "world schema is version {}, this build needs {}; run migrate --plan, then --apply",
            plan.current, plan.head
        )));
    }
    let info = fsx_storage::identify(&conn, &cfg.world)?;
    if let Some(e) = &cfg.economy {
        fsx_storage::economy::check_currency(&conn, e.currency)?;
    }
    // An independent scan: integrity and foreign keys.
    migrate::verify_integrity(&conn)?;
    let groups = groups_admin::verify(cfg, &conn)?;
    // What serve would sync; a definition change that needs a migration fails.
    let inventory = inventory::pending(cfg, &conn)?;
    let shop = shop::pending(cfg, &conn)?;
    // Status definitions to seed and values a stopped core left decaying.
    let status = needs::pending(cfg, &conn)?;
    // The world's default account kind and wallets still to assign one.
    let money = money_ext::pending(cfg, &conn)?;
    // The credential profile serve would load, never its key material.
    let refused = |e| {
        Failure::Refused(format!(
            "credentials: {e}; run provision for a new installation or credentials rotate to replace the profile"
        ))
    };
    renewal::preflight(cfg).map_err(refused)?;
    let creds = tls::load(cfg).ok();
    let mut out = summary(cfg);
    out["ok"] = true.into();
    if let Some(pending) = inventory {
        out["inventory"] = json!({"pending": pending});
    }
    if let Some(pending) = shop {
        out["shop"] = json!({"pending": pending});
    }
    if let Some(pending) = status {
        out["status"] = json!({"pending": pending});
    }
    if let Some(pending) = money {
        out["money"] = json!({"pending": pending});
    }
    if let Some(groups) = groups {
        out["groups"] = groups;
    }
    out["storage"] = json!({
        "schema": info.schema,
        "era": info.era.as_str(),
        "lastSequence": info.last_sequence,
        "integrity": "ok",
        "ownedByRunningCore": owned,
    });
    out["credentials"] = json!({
        "profile": cfg.adapter.credential_profile,
        "daysLeft": tls::days_left(&credentials::profile_dir(cfg)),
        "renewal": renewal::due(cfg, false),
        "previousAdapterPins": credentials::pins_in(&credentials::profile_dir(cfg).join(credentials::PREVIOUS)),
        "adapterPins": creds.iter().flat_map(|c| &c.pins).map(|p| credentials::hex(p)).collect::<Vec<_>>(),
    });
    // Reported rather than implied: `check` leaves these to the
    // operator. Package integrity is checked against the package's
    // SHA256SUMS before install.
    out["notChecked"] = json!(["disk headroom", "package integrity"]);
    // Warnings only: risky FXServer settings never fail check.
    if let Some(path) = server_cfg {
        let own = credentials::profile_dir(cfg).join("adapter/adapter.cfg");
        out["advisories"] = advisories::check(path, &own)
            .map_err(Failure::Refused)?
            .into();
    }
    log::event("check.passed", json!({"configDigest": cfg.digest()}));
    Ok(out)
}

/// Create an absent world and its first operation era.
fn init(cfg: &Config) -> Result<Value, Failure> {
    let db = &cfg.storage.path;
    let parent = db.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = parent
        && !dir.is_dir()
    {
        return Err(Failure::Refused(format!(
            "data directory {} does not exist; create it with restricted permissions first",
            dir.display()
        )));
    }
    let _lock = WorldLock::acquire_within(db, LOCK_WAIT)?;
    let era = new_era()?;
    let info = fsx_storage::init(db, &cfg.world, &era, unix_now())?;
    log::event(
        "world.created",
        json!({"world": info.world.as_str(), "schema": info.schema}),
    );
    let mut conn = fsx_storage::open(db, Access::ReadWrite)?;
    let groups = groups_admin::seed(cfg, &mut conn)?;
    let synced = inventory::sync(cfg, &mut conn, unix_now())?;
    let shop = shop::sync(cfg, &mut conn, unix_now())?;
    let status = needs::sync(cfg, &mut conn, unix_now_ms())?;
    let money = money_ext::sync(cfg, &mut conn, unix_now())?;
    drop(conn);
    let mut out = summary(cfg);
    out["ok"] = true.into();
    if let Some(money) = money {
        out["money"] = money;
    }
    if let Some(synced) = synced {
        out["inventory"] = synced;
    }
    if let Some(shop) = shop {
        out["shop"] = shop;
    }
    if let Some(status) = status {
        out["status"] = status;
    }
    if let Some(groups) = groups {
        out["groups"] = groups;
    }
    out["created"] =
        json!({"era": info.era.as_str(), "schema": info.schema, "sqlite": rusqlite_version()});
    Ok(out)
}

fn plan_json(plan: &fsx_storage::Plan) -> Value {
    json!({
        "current": plan.current,
        "head": plan.head,
        "pending": plan.pending.iter().filter_map(|v| migrate::migration(*v)).map(|m| {
            json!({"version": m.version, "name": m.name, "checksum": m.checksum()})
        }).collect::<Vec<_>>(),
    })
}

/// How long an offline command waits for a momentary lock holder, such as a
/// concurrent `check`, before refusing. A running core holds it indefinitely.
const LOCK_WAIT: Duration = Duration::from_secs(2);

fn open_owned(
    cfg: &Config,
    access: Access,
) -> Result<(WorldLock, fsx_storage::rusqlite::Connection), Failure> {
    let db = &cfg.storage.path;
    // A missing world is the operator's to fix: refuse before the lock file.
    fsx_storage::require_world(db)?;
    let lock = WorldLock::acquire_within(db, LOCK_WAIT)?;
    let conn = fsx_storage::open(db, access)?;
    if access == Access::ReadWrite {
        arm_offline(cfg);
    }
    Ok((lock, conn))
}

fn arm_offline(_: &Config) {}

/// Show the ordered migrations still to apply.
fn migrate_plan(cfg: &Config) -> Result<Value, Failure> {
    // Read-only: a plan never changes the file, even a foreign one.
    let (_lock, conn) = open_owned(cfg, Access::ReadOnly)?;
    let plan = migrate::plan(&conn)?;
    check_world_if_any(&conn, &cfg.world, &plan)?;
    Ok(json!({"ok": true, "world": cfg.world.as_str(), "plan": plan_json(&plan)}))
}

/// Snapshot and verify, apply pending migrations, then reopen and verify.
fn migrate_apply(cfg: &Config) -> Result<Value, Failure> {
    let (lock, mut conn) = open_owned(cfg, Access::ReadWrite)?;
    let plan = migrate::plan(&conn)?;
    check_world_if_any(&conn, &cfg.world, &plan)?;
    if plan.is_current() {
        preflight(cfg, &conn)?;
        let groups = groups_admin::seed(cfg, &mut conn)?;
        let synced = inventory::sync(cfg, &mut conn, unix_now())?;
        let shop = shop::sync(cfg, &mut conn, unix_now())?;
        let status = needs::sync(cfg, &mut conn, unix_now_ms())?;
        let money = money_ext::sync(cfg, &mut conn, unix_now())?;
        let mut out = json!({
            "ok": true, "world": cfg.world.as_str(), "applied": [], "schema": plan.current,
            "inventory": synced,
        });
        if let Some(shop) = shop {
            out["shop"] = shop;
        }
        if let Some(status) = status {
            out["status"] = status;
        }
        if let Some(money) = money {
            out["money"] = money;
        }
        if let Some(groups) = groups {
            out["groups"] = groups;
        }
        return Ok(out);
    }
    // Snapshot and verify, apply each step, reopen and verify: the same
    // procedure a staging restore runs on an older image.
    let db = &cfg.storage.path;
    let (up, mut reopened) = migrate::upgrade(conn, db, db, &cfg.world, unix_now_ms())?;
    let (info, applied, snapshot) = (up.info, up.applied, up.snapshot);
    preflight(cfg, &reopened)?;
    let groups = groups_admin::seed(cfg, &mut reopened)?;
    // Seed or verify the catalog under the same lock, on the new schema.
    let synced = inventory::sync(cfg, &mut reopened, unix_now())?;
    let shop = shop::sync(cfg, &mut reopened, unix_now())?;
    let status = needs::sync(cfg, &mut reopened, unix_now_ms())?;
    let money = money_ext::sync(cfg, &mut reopened, unix_now())?;
    drop(reopened);
    drop(lock);
    log::event(
        "world.migrated",
        json!({"from": plan.current, "to": info.schema}),
    );
    let mut out = json!({
        "ok": true,
        "world": cfg.world.as_str(),
        "from": plan.current,
        "applied": applied,
        "schema": info.schema,
        "snapshot": snapshot.display().to_string(),
        "inventory": synced,
    });
    if let Some(shop) = shop {
        out["shop"] = shop;
    }
    if let Some(status) = status {
        out["status"] = status;
    }
    if let Some(money) = money {
        out["money"] = money;
    }
    if let Some(groups) = groups {
        out["groups"] = groups;
    }
    Ok(out)
}

/// Every module's configured definitions are compared with the stored ones,
/// read-only, before any of them is written, so a start that one module
/// refuses leaves the others' definitions as they were too.
pub(crate) fn preflight(
    cfg: &Config,
    conn: &fsx_storage::rusqlite::Connection,
) -> Result<(), StorageError> {
    groups_admin::verify(cfg, conn)?;
    inventory::pending(cfg, conn)?;
    shop::pending(cfg, conn)?;
    needs::pending(cfg, conn)?;
    money_ext::pending(cfg, conn)?;
    Ok(())
}

/// A world past version 0 must belong to the configured world before any
/// migration touches it.
fn check_world_if_any(
    conn: &fsx_storage::rusqlite::Connection,
    world: &WorldId,
    plan: &fsx_storage::Plan,
) -> Result<(), Failure> {
    if plan.current == 0 {
        return Err(Failure::Refused(
            "database holds no FSX world; run init".into(),
        ));
    }
    fsx_storage::world::check_world(conn, world)?;
    Ok(())
}

/// 128 bits from the operating system's secure random source.
fn new_era() -> Result<EraId, Failure> {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 16];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Failure::Runtime("secure random source unavailable".into()))?;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    EraId::parse(&hex).map_err(|e| Failure::Runtime(e.to_string()))
}

fn unix_now() -> i64 {
    unix_now_ms().div_euclid(1000)
}

/// Milliseconds since the Unix epoch: backup and snapshot names.
fn unix_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn arm_abort() {}
