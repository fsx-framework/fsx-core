// SPDX-License-Identifier: GPL-3.0-only
//! Backups and staging restores.
//!
//! A backup is an online, consistent copy made with the SQLite backup API
//! from a read-only connection, so it runs beside a live core. The copy is
//! switched to a rollback journal so it is a single self-contained file, and
//! a manifest records what it holds. Any schema this build knows can be
//! backed up, verified and restored, so a world can be saved before its
//! migration and an older image can come back. A restore only ever writes
//! into an empty directory and works under a `.restoring` name until it is
//! complete: it verifies the image, migrates an older one forward exactly
//! as `migrate --apply` would, then seals every restored era and opens a
//! fresh one, so an operation ID minted before the recovery point can never
//! execute after it. Only then is the file renamed into place; an
//! interrupted restore leaves no world, and every command refuses its
//! directory.

use crate::conn::{Access, open};
use crate::migrate::{
    MAX_SAME_STAMP, Upgraded, drop_empty_sidecars, plan, read_only, stamp, standalone, upgrade,
    verify_integrity,
};
use crate::world::{describe, identify, sync_dir};
use crate::{StorageError, WorldInfo, sidecar};
use fsx_types::{EraId, WorldId};
use rusqlite::{Connection, TransactionBehavior};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Pages copied per backup step, and the pause that lets the writer run.
const STEP_PAGES: i32 = 256;
const STEP_PAUSE: Duration = Duration::from_millis(5);

/// What a backup file holds. Stored beside it as `<file>.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub world: String,
    pub schema: u32,
    pub era: String,
    pub last_sequence: i64,
    pub created_at: i64,
    pub sha256: String,
    pub sqlite: String,
}

impl Manifest {
    pub fn to_json(&self) -> String {
        let v = serde_json::json!({
            "format": FORMAT,
            "world": self.world,
            "schema": self.schema,
            "era": self.era,
            "lastSequence": self.last_sequence,
            "createdAt": self.created_at,
            "sha256": self.sha256,
            "sqlite": self.sqlite,
        });
        format!("{v}\n")
    }

    /// Parse a manifest: every field with its type, nothing else.
    pub fn parse(text: &str) -> Result<Manifest, StorageError> {
        let bad = || StorageError::refused("backup manifest is not valid");
        let v: serde_json::Value = serde_json::from_str(text).map_err(|_| bad())?;
        let obj = v.as_object().ok_or_else(bad)?;
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        if keys
            != [
                "createdAt",
                "era",
                "format",
                "lastSequence",
                "schema",
                "sha256",
                "sqlite",
                "world",
            ]
        {
            return Err(bad());
        }
        let text = |k: &str| obj[k].as_str().map(str::to_owned).ok_or_else(bad);
        let int = |k: &str| obj[k].as_i64().ok_or_else(bad);
        if text("format")? != FORMAT {
            return Err(bad());
        }
        Ok(Manifest {
            world: text("world")?,
            schema: u32::try_from(int("schema")?).map_err(|_| bad())?,
            era: text("era")?,
            last_sequence: int("lastSequence")?,
            created_at: int("createdAt")?,
            sha256: text("sha256")?,
            sqlite: text("sqlite")?,
        })
    }
}

const FORMAT: &str = "fsx-backup-1";

fn sha256_file(path: &Path) -> Result<String, StorageError> {
    let mut file = std::fs::File::open(path).map_err(|e| StorageError::failed("checksum", e))?;
    sha256_copy(&mut file, None)
}

/// SHA-256 of everything `from` yields, written on to `to` if given.
fn sha256_copy(
    from: &mut std::fs::File,
    mut to: Option<&mut std::fs::File>,
) -> Result<String, StorageError> {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = from
            .read(&mut buf)
            .map_err(|e| StorageError::failed("checksum", e))?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
        if let Some(out) = to.as_mut() {
            out.write_all(&buf[..n])
                .map_err(|e| StorageError::failed("restore copy", e))?;
        }
    }
    Ok(ctx
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Copy the verified image `file` into the new file `work`, hashing what
/// was actually copied: an image replaced after its verification is
/// refused, never restored. `work` is created fresh, so it never inherits
/// the image's permissions.
fn copy_verified(file: &Path, work: &Path, sha256: &str) -> Result<(), StorageError> {
    let mut from =
        std::fs::File::open(file).map_err(|e| StorageError::failed("restore copy", e))?;
    let mut to = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(work)
        .map_err(|e| StorageError::failed("restore copy", e))?;
    let copied = sha256_copy(&mut from, Some(&mut to))?;
    if copied != sha256 {
        return Err(StorageError::refused(
            "the backup changed after it was verified; it was not restored",
        ));
    }
    to.sync_all()
        .map_err(|e| StorageError::failed("restore sync", e))
}

pub fn manifest_path(file: &Path) -> PathBuf {
    sidecar(file, ".json")
}

const VERIFIED_FORMAT: &str = "fsx-backup-verified-1";

/// The record a passed verification leaves beside a backup. It is kept
/// apart from the manifest, whose fields are fixed, so every build still
/// reads every manifest.
pub fn verified_path(file: &Path) -> PathBuf {
    sidecar(file, ".verified")
}

/// Record that `file` passed `verify` with `manifest` at `now` (seconds).
/// The record names the checksum it vouches for, so it never vouches for
/// an image that replaced the verified one.
pub fn record_verified(file: &Path, manifest: &Manifest, now: i64) -> Result<(), StorageError> {
    let path = verified_path(file);
    let staging = sidecar(&path, ".tmp");
    let v = serde_json::json!({"format": VERIFIED_FORMAT, "sha256": manifest.sha256, "verifiedAt": now});
    std::fs::write(&staging, format!("{v}\n"))
        .and_then(|()| std::fs::rename(&staging, &path))
        .map_err(|e| StorageError::failed("verification record", e))
}

/// When `file`, as `manifest` describes it, last passed verification, or
/// None if nothing records that.
pub fn verified_at(file: &Path, manifest: &Manifest) -> Option<i64> {
    let text = std::fs::read_to_string(verified_path(file)).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let ours = v["format"] == VERIFIED_FORMAT && v["sha256"] == manifest.sha256.as_str();
    if ours { v["verifiedAt"].as_i64() } else { None }
}

/// Back up the world at `db` into a new file in `dir`, named
/// `<world>-<unix ms, 13 digits>-<nn>.fsxbak`. Names sort by creation time,
/// then by counter; two backups in the same millisecond, even from two
/// processes, take different names, because each name is claimed by
/// creating its file exclusively. Returns the file and its manifest.
pub fn backup_into(
    db: &Path,
    world: &WorldId,
    dir: &Path,
    now_ms: i64,
) -> Result<(PathBuf, Manifest), StorageError> {
    for n in 0..MAX_SAME_STAMP {
        let file = dir.join(format!("{}-{}.fsxbak", world.as_str(), stamp(now_ms, n)));
        if manifest_path(&file).exists() {
            continue;
        }
        match claim(&file) {
            Ok(()) => {
                return write_backup(db, world, &file, now_ms.div_euclid(1000)).map(|m| (file, m));
            }
            Err(Claim::Taken) => continue,
            Err(Claim::Failed(e)) => return Err(e),
        }
    }
    Err(StorageError::Failed(format!(
        "no free backup name in {} for this millisecond",
        dir.display()
    )))
}

enum Claim {
    Taken,
    Failed(StorageError),
}

/// Create `file` empty and exclusively: the name is ours or taken.
fn claim(file: &Path) -> Result<(), Claim> {
    match std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(file)
    {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(Claim::Taken),
        Err(e) => Err(Claim::Failed(StorageError::failed("backup", e))),
    }
}

/// Copy the live world at `db` into `dest` (which must not exist), verify
/// the copy and write its manifest. Works while a core owns the world, and
/// on a world whose schema this build knows but has not migrated yet.
pub fn backup(db: &Path, world: &WorldId, dest: &Path, now: i64) -> Result<Manifest, StorageError> {
    if manifest_path(dest).exists() {
        return Err(never_overwrites(dest));
    }
    match claim(dest) {
        Ok(()) => write_backup(db, world, dest, now),
        Err(Claim::Taken) => Err(never_overwrites(dest)),
        Err(Claim::Failed(e)) => Err(e),
    }
}

fn never_overwrites(dest: &Path) -> StorageError {
    StorageError::refused(format!(
        "{} already exists; a backup never overwrites",
        dest.display()
    ))
}

/// Fill the claimed, empty `dest`. On any failure nothing usable remains.
fn write_backup(
    db: &Path,
    world: &WorldId,
    dest: &Path,
    now: i64,
) -> Result<Manifest, StorageError> {
    let result = (|| {
        let source = open(db, Access::ReadOnly)?;
        describe(&source, world)?;
        {
            let mut out = Connection::open(dest).map_err(|e| StorageError::failed("backup", e))?;
            {
                let step = rusqlite::backup::Backup::new(&source, &mut out)
                    .map_err(|e| StorageError::failed("backup", e))?;
                step.run_to_completion(STEP_PAGES, STEP_PAUSE, None)
                    .map_err(|e| StorageError::failed("backup", e))?;
            }
            // One self-contained file: no WAL beside the image.
            standalone(&out, "backup")?;
        }
        std::fs::File::options()
            .write(true)
            .open(dest)
            .and_then(|f| f.sync_all())
            .map_err(|e| StorageError::failed("backup sync", e))?;
        let (info, checked) = inspect(dest, world)?;
        drop_empty_sidecars(dest)?;
        write_manifest(dest, &info, checked, now)
    })();
    if result.is_err() {
        // Never leave a partial image that looks usable.
        for f in [
            dest.to_path_buf(),
            manifest_path(dest),
            sidecar(dest, "-journal"),
            sidecar(dest, "-wal"),
            sidecar(dest, "-shm"),
        ] {
            let _ = std::fs::remove_file(f);
        }
    }
    result
}

/// Write the manifest of the verified image `file`, which holds `info` and
/// has checksum `sha256`, and make it durable.
fn write_manifest(
    file: &Path,
    info: &WorldInfo,
    sha256: String,
    now: i64,
) -> Result<Manifest, StorageError> {
    let manifest = Manifest {
        world: info.world.as_str().to_owned(),
        schema: info.schema,
        era: info.era.as_str().to_owned(),
        last_sequence: info.last_sequence,
        created_at: now,
        sha256,
        sqlite: rusqlite::version().to_owned(),
    };
    std::fs::write(manifest_path(file), manifest.to_json())
        .map_err(|e| StorageError::failed("backup manifest", e))?;
    sync_dir(file)?;
    Ok(manifest)
}

/// Give a verified pre-migration snapshot of a world holding `info` its
/// manifest, so it is a backup like any other: `verify-backup` checks it
/// and `restore --staging` brings it back with the package of its schema.
pub(crate) fn manifest_snapshot(
    file: &Path,
    info: &WorldInfo,
    now: i64,
) -> Result<Manifest, StorageError> {
    write_manifest(file, info, sha256_file(file)?, now)
}

/// Open a backup image read-only and check it on its own: integrity,
/// foreign keys, a schema this build knows (its own or an older one), the
/// expected world. Returns its identity and the file's checksum.
fn inspect(file: &Path, world: &WorldId) -> Result<(WorldInfo, String), StorageError> {
    let checksum = sha256_file(file)?;
    let conn = read_only(file)?;
    verify_integrity(&conn)?;
    let info = describe(&conn, world)?;
    Ok((info, checksum))
}

/// Check a backup against its manifest without changing it. An image at an
/// older schema verifies; restoring it migrates the restored copy forward.
pub fn verify(file: &Path, world: &WorldId) -> Result<Manifest, StorageError> {
    let text = std::fs::read_to_string(manifest_path(file))
        .map_err(|e| StorageError::failed("backup manifest", e))?;
    let manifest = Manifest::parse(&text)?;
    if manifest.world != world.as_str() {
        return Err(StorageError::refused(
            "backup belongs to another world; it was not opened",
        ));
    }
    let (info, checksum) = inspect(file, world)?;
    if checksum != manifest.sha256 {
        return Err(StorageError::refused(
            "backup checksum does not match its manifest",
        ));
    }
    if info.last_sequence != manifest.last_sequence
        || info.era.as_str() != manifest.era
        || info.schema != manifest.schema
    {
        return Err(StorageError::refused(
            "backup contents do not match its manifest",
        ));
    }
    Ok(manifest)
}

/// The name a staging restore works under until it is complete.
const RESTORING: &str = ".restoring";

/// Whether a restore into `db`'s path started and never completed.
pub fn restore_incomplete(db: &Path) -> bool {
    sidecar(db, RESTORING).exists()
}

/// Refuse `db` if a restore into its path started and never completed: the
/// working file holds no usable world and must not be mistaken for one.
pub fn refuse_incomplete_restore(db: &Path) -> Result<(), StorageError> {
    let work = sidecar(db, RESTORING);
    if work.exists() {
        let dir = db
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        return Err(StorageError::refused(format!(
            "a restore into {} did not complete ({} remains); it holds no usable world: \
             remove that directory and restore again",
            dir.display(),
            work.display()
        )));
    }
    Ok(())
}

/// What a staging restore produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Restored {
    /// The verified backup's manifest.
    pub manifest: Manifest,
    /// The restored database, complete and in place.
    pub path: PathBuf,
    /// The forward migration of an image older than this build.
    pub upgraded: Option<Upgraded>,
    /// The restored world: this build's schema, the fresh era open.
    pub info: WorldInfo,
}

/// Restore a verified backup into `dir`, which must be empty, as
/// `dir/<file name>`. An image at an older schema is migrated forward with
/// [`upgrade`], the procedure of `migrate --apply`: a verified standalone
/// snapshot, one transaction per step, then a reopen with identity,
/// integrity and foreign key checks. Then every restored era is sealed and
/// `fresh_era` opened, so no ID minted before the recovery point can
/// execute. The work happens under `<file name>.restoring`, renamed into
/// place only when complete.
pub fn restore_staging(
    file: &Path,
    world: &WorldId,
    dir: &Path,
    file_name: &str,
    fresh_era: &EraId,
    now_ms: i64,
) -> Result<Restored, StorageError> {
    let manifest = verify(file, world)?;
    std::fs::create_dir_all(dir).map_err(|e| StorageError::failed("restore", e))?;
    let target = dir.join(file_name);
    refuse_incomplete_restore(&target)?;
    if std::fs::read_dir(dir)
        .map_err(|e| StorageError::failed("restore", e))?
        .next()
        .is_some()
    {
        return Err(StorageError::refused(format!(
            "{} is not empty; a restore only writes into an empty directory",
            dir.display()
        )));
    }
    let work = sidecar(&target, RESTORING);
    let (upgraded, info) = restore_into(file, world, &work, &target, fresh_era, &manifest, now_ms)
        .map_err(|e| {
            let note = format!(
                "; the restore did not complete: remove {} and restore again",
                dir.display()
            );
            match e {
                StorageError::Refused(m) => StorageError::Refused(m + &note),
                StorageError::Failed(m) => StorageError::Failed(m + &note),
            }
        })?;
    Ok(Restored {
        manifest,
        path: target,
        upgraded,
        info,
    })
}

/// The steps of [`restore_staging`] after its checks: copy into `work`,
/// migrate forward if needed, seal, then rename `work` to `target`.
fn restore_into(
    file: &Path,
    world: &WorldId,
    work: &Path,
    target: &Path,
    fresh_era: &EraId,
    manifest: &Manifest,
    now_ms: i64,
) -> Result<(Option<Upgraded>, WorldInfo), StorageError> {
    copy_verified(file, work, &manifest.sha256)?;
    sync_dir(work)?;
    {
        // Back to the live profile.
        let conn = Connection::open(work).map_err(|e| StorageError::failed("restore", e))?;
        conn.execute_batch("PRAGMA journal_mode = WAL;")
            .map_err(|e| StorageError::failed("restore", e))?;
    }
    let mut conn = open(work, Access::ReadWrite)?;
    let mut upgraded = None;
    if !plan(&conn)?.is_current() {
        let (u, reopened) = upgrade(conn, work, target, world, now_ms)?;
        upgraded = Some(u);
        conn = reopened;
    }
    seal_restored(
        &mut conn,
        world,
        fresh_era,
        manifest,
        now_ms.div_euclid(1000),
    )?;
    let info = identify(&conn, world)?;
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .map_err(|e| StorageError::failed("restore checkpoint", e))?;
    conn.close()
        .map_err(|(_, e)| StorageError::failed("restore close", e))?;
    if sidecar(work, "-wal").exists() {
        return Err(StorageError::Failed(
            "restore: WAL file remained after checkpoint".into(),
        ));
    }
    // The directory was empty and the target name never existed, so this
    // rename replaces nothing.
    std::fs::rename(work, target).map_err(|e| StorageError::failed("restore rename", e))?;
    sync_dir(target)?;
    Ok((upgraded, info))
}

/// Seal every restored era, open `fresh_era` and audit the restore, in one
/// transaction on a restored copy at this build's schema.
fn seal_restored(
    conn: &mut Connection,
    world: &WorldId,
    fresh_era: &EraId,
    manifest: &Manifest,
    now: i64,
) -> Result<(), StorageError> {
    identify(conn, world)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| StorageError::failed("restore", e))?;
    tx.execute(
        "UPDATE operation_eras SET state = 'sealed', sealed_at = ?1 WHERE state = 'open'",
        [now],
    )
    .map_err(|e| StorageError::failed("restore seal", e))?;
    tx.execute(
        "INSERT INTO operation_eras (era_id, state, opened_at) VALUES (?1, 'open', ?2)",
        rusqlite::params![fresh_era.as_str(), now],
    )
    .map_err(|e| StorageError::failed("restore era", e))?;
    tx.execute(
        "INSERT INTO audit_events (sequence, action, subject, at) VALUES (NULL, 'world.restored', ?1, ?2)",
        rusqlite::params![manifest.sha256, now],
    )
    .map_err(|e| StorageError::failed("restore audit", e))?;
    tx.commit()
        .map_err(|e| StorageError::failed("restore commit", e))
}

/// The newest backup of `world` in `dir` by its manifest's creation time,
/// then by name, and how many manifests name `world`. Reads manifests only:
/// run `verify-backup` to check an image.
pub fn newest(
    dir: &Path,
    world: &WorldId,
) -> Result<(Option<(PathBuf, Manifest)>, usize), StorageError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((None, 0)),
        Err(e) => return Err(StorageError::failed("backup directory", e)),
    };
    let mut best: Option<(PathBuf, Manifest)> = None;
    let mut count = 0;
    for entry in entries {
        let path = entry
            .map_err(|e| StorageError::failed("backup directory", e))?
            .path();
        let Some(image) = path
            .to_str()
            .and_then(|p| p.strip_suffix(".json"))
            .filter(|p| p.ends_with(".fsxbak"))
            .map(PathBuf::from)
        else {
            continue;
        };
        let Some(m) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| Manifest::parse(&t).ok())
            .filter(|m| m.world == world.as_str())
        else {
            continue;
        };
        if !image.exists() {
            continue;
        }
        count += 1;
        let newer = best
            .as_ref()
            .is_none_or(|(p, b)| (m.created_at, &image) > (b.created_at, p));
        if newer {
            best = Some((image, m));
        }
    }
    Ok((best, count))
}
