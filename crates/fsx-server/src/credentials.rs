// SPDX-License-Identifier: GPL-3.0-only
//! Credential profiles.
//!
//! A profile lives at `<config dir>/credentials/<profile>/`:
//!
//! | File | Holds |
//! |---|---|
//! | `ca.pem` | The installation root. Its key is discarded after signing. |
//! | `core.pem`, `core.key.pem` | The core identity `core.<world>.fsx.invalid` |
//! | `adapter.sha256` | Pins of authorized adapter certificates, one per line |
//! | `adapter/` | The adapter's own material, to move to the FXServer side |
//! | `previous/` | After a renewal: the profile before it, without `adapter/` |
//! | `next/` | A renewal that stopped midway; the next start finishes it |
//!
//! `adapter/adapter.cfg` delivers the bundle as the server-only ConVar
//! `fsx_link`, restricted to `fsx_core`, which reads it once and overwrites
//! it with `removed` (the txAdmin pattern; FXServer prints any ConVar on a
//! console query by name).
//!
//! On Unix every directory these commands create, `credentials/` included,
//! is 0700 and every file holding a private key 0600, whatever the umask;
//! `serve` refuses a core key that group or others can read.
//!
//! `provision` creates the first profile. `credentials rotate` replaces the
//! whole profile while the core is stopped: a new root, core and adapter
//! identity, so the retired adapter certificate neither chains to the
//! trusted root nor matches a pin. The root key is never stored, so no later
//! certificate can be issued under an old root.
//! A running core renews a profile by itself and trusts the one before it
//! until that runs out (`renewal.rs`).

use crate::config::Config;
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
    SerialNumber, SigningKey,
};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::json;
use std::io::Write;
use std::path::{Path, PathBuf};
use time::{Duration, OffsetDateTime};

pub const MAX_DAYS: u32 = 90;
pub const DEFAULT_DAYS: u32 = 90;
pub const CONVAR: &str = "fsx_link";
/// Where a renewed profile keeps the one before it.
pub const PREVIOUS: &str = "previous";

pub fn core_name(world: &str) -> String {
    format!("core.{world}.fsx.invalid")
}

pub fn adapter_name(world: &str) -> String {
    format!("adapter.{world}.fsx.invalid")
}

/// The profile directory for `cfg`.
pub fn profile_dir(cfg: &Config) -> PathBuf {
    cfg.dir
        .join("credentials")
        .join(&cfg.adapter.credential_profile)
}

fn err(context: &str) -> impl Fn(rcgen::Error) -> String + '_ {
    move |e| format!("{context}: {e}")
}

fn random16() -> Result<[u8; 16], String> {
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "secure random source unavailable".to_string())?;
    Ok(bytes)
}

fn serial() -> Result<SerialNumber, String> {
    let mut bytes = random16()?;
    bytes[0] &= 0x7f; // positive INTEGER
    bytes[0] |= 0x01; // no leading zero octet
    Ok(SerialNumber::from_slice(&bytes))
}

fn validity(params: &mut CertificateParams, days: u32) {
    let from = OffsetDateTime::now_utc();
    params.not_before = from - Duration::minutes(5);
    params.not_after = from + Duration::days(days.into());
}

fn leaf(
    name: &str,
    usage: ExtendedKeyUsagePurpose,
    days: u32,
    issuer: &Issuer<'_, impl SigningKey>,
) -> Result<(String, String, Vec<u8>), String> {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(err("key"))?;
    let mut params = CertificateParams::new(vec![name.to_owned()]).map_err(err("name"))?;
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, name);
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![usage];
    params.use_authority_key_identifier_extension = true;
    params.serial_number = Some(serial()?);
    validity(&mut params, days);
    let cert = params.signed_by(&key, issuer).map_err(err("sign"))?;
    Ok((cert.pem(), key.serialize_pem(), cert.der().to_vec()))
}

/// The mode of a credential directory: the service account only.
pub const DIR_MODE: u32 = 0o700;
/// The mode of a file holding a private key.
pub const SECRET_MODE: u32 = 0o600;
/// The mode of a certificate or pin file, inside a private directory.
pub const PUBLIC_MODE: u32 = 0o644;

/// Set `path` to exactly `mode` (Unix). The umask only narrows the mode a
/// file or directory is created with, and an unusual one could narrow it
/// too far, so the final mode is set explicitly. On Windows the
/// directory's ACL applies (record it per host).
#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|e| format!("cannot restrict {}: {e}", path.display()))
}

#[cfg(not(unix))]
fn set_mode(_: &Path, _: u32) -> Result<(), String> {
    Ok(())
}

/// Create `dir` and its missing parents, each one private to the service
/// account ([`DIR_MODE`] on Unix, whatever the umask). Directories that
/// already exist keep their mode: the operator chose it.
pub fn private_dirs(dir: &Path) -> Result<(), String> {
    let mut missing = Vec::new();
    let mut at = Some(dir);
    while let Some(p) = at.filter(|p| !p.as_os_str().is_empty() && !p.exists()) {
        missing.push(p);
        at = p.parent();
    }
    for p in missing.into_iter().rev() {
        match std::fs::create_dir(p) {
            Ok(()) => set_mode(p, DIR_MODE)?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && p.is_dir() => {}
            Err(e) => return Err(format!("cannot create {}: {e}", p.display())),
        }
    }
    Ok(())
}

/// Create a file that must not exist: a secret is [`SECRET_MODE`] and
/// anything else [`PUBLIC_MODE`] on Unix, whatever the umask.
pub fn write(path: &Path, contents: &str, secret: bool) -> Result<(), String> {
    let mode = if secret { SECRET_MODE } else { PUBLIC_MODE };
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    set_mode(path, mode)?;
    file.write_all(contents.as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

pub fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Create the credential profile for `cfg`. Refuses a non-empty directory.
pub fn provision(cfg: &Config, days: u32) -> Result<serde_json::Value, String> {
    let out = profile_dir(cfg);
    if out.exists()
        && std::fs::read_dir(&out)
            .map_err(|e| format!("{}: {e}", out.display()))?
            .next()
            .is_some()
    {
        return Err(format!(
            "{} is not empty; refusing to overwrite credentials",
            out.display()
        ));
    }
    generate(cfg, &out, days, None)
}

/// Write a complete profile for `cfg` into `out`, which may exist only as
/// an empty directory. The adapter trusts the new root and, for a renewal,
/// `also`: the PEM of the root before it.
pub fn generate(
    cfg: &Config,
    out: &Path,
    days: u32,
    also: Option<&str>,
) -> Result<serde_json::Value, String> {
    if days == 0 || days > MAX_DAYS {
        return Err(format!("days must be from 1 to {MAX_DAYS}"));
    }
    let adapter_dir = out.join("adapter");
    private_dirs(&adapter_dir)?;

    let world = cfg.world.as_str();
    let root_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(err("root key"))?;
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    // A random suffix keeps two installations' roots distinguishable.
    let tag = hex(&random16()?);
    params.distinguished_name.push(
        DnType::CommonName,
        format!("FSX root {world} {}", &tag[..12]),
    );
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.serial_number = Some(serial()?);
    validity(&mut params, days);
    let root_key_pem = root_key.serialize_pem();
    let root = CertifiedIssuer::self_signed(params.clone(), root_key).map_err(err("root"))?;
    let ca_pem = root.pem();
    let issuer = Issuer::new(
        params,
        KeyPair::from_pem(&root_key_pem).map_err(err("root key"))?,
    );
    // The root key exists only in memory and is dropped with this function.

    let core = core_name(world);
    let adapter = adapter_name(world);
    let (core_pem, core_key, _) = leaf(&core, ExtendedKeyUsagePurpose::ServerAuth, days, &issuer)?;
    let (adapter_pem, adapter_key, adapter_der) =
        leaf(&adapter, ExtendedKeyUsagePurpose::ClientAuth, days, &issuer)?;
    let pin = hex(&sha256(&adapter_der));

    let bundle = json!({
        "world": world,
        "host": cfg.adapter.listen.ip().to_string(),
        "port": cfg.adapter.listen.port(),
        "serverName": core,
        "ca": format!("{ca_pem}{}", also.unwrap_or_default()),
        "cert": adapter_pem,
        "key": adapter_key,
    })
    .to_string();
    let convars = adapter_cfg(&base64(bundle.as_bytes()));

    write(&out.join("ca.pem"), &ca_pem, false)?;
    write(&out.join("core.pem"), &core_pem, false)?;
    write(&out.join("core.key.pem"), &core_key, true)?;
    write(&out.join("adapter.sha256"), &format!("{pin}\n"), false)?;
    write(&adapter_dir.join("adapter.json"), &bundle, true)?;
    write(&adapter_dir.join("adapter.cfg"), &convars, true)?;
    Ok(json!({
        "profile": cfg.adapter.credential_profile,
        "coreName": core,
        "adapterName": adapter,
        "adapterSha256": pin,
        "days": days,
        "adapterFiles": adapter_dir.display().to_string(),
    }))
}

/// An I/O failure on `path`, for the operator.
pub fn io(path: &Path) -> impl Fn(std::io::Error) -> String + '_ {
    move |e| format!("{}: {e}", path.display())
}

/// `<profile>.<suffix>` beside the profile directory.
fn beside(dir: &Path, suffix: &str) -> PathBuf {
    let mut name = dir.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// The adapter pins a profile trusts, as written; unreadable pins read as
/// none, since a rotation replaces them anyway.
pub fn pins_in(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("adapter.sha256"))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| l.len() == 64 && l.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_owned)
        .collect()
}

/// Settle a rotation that stopped midway, so the profile directory holds
/// exactly one complete profile. Before the swap the old profile is still
/// the trusted one: the new material is discarded. After the swap only the
/// retired profile's removal was left.
pub fn settle(dir: &Path) -> Result<Option<&'static str>, String> {
    let next = beside(dir, ".next");
    let retired = beside(dir, ".retired");
    let mut settled = None;
    if retired.exists() {
        if dir.exists() {
            std::fs::remove_dir_all(&retired).map_err(io(&retired))?;
            settled = Some("finished");
        } else {
            std::fs::rename(&retired, dir).map_err(io(&retired))?;
            settled = Some("rolled back");
        }
    }
    if next.exists() {
        std::fs::remove_dir_all(&next).map_err(io(&next))?;
        settled.get_or_insert("rolled back");
    }
    Ok(settled)
}

/// Whether a rotation stopped midway and [`settle`] has work to do.
pub fn interrupted(dir: &Path) -> bool {
    beside(dir, ".next").exists() || beside(dir, ".retired").exists()
}

/// Replace the profile for `cfg` with a new root, core and adapter identity.
/// The caller holds the world lock, so no core is serving with the old trust
/// loaded. The new profile is written whole beside the old one, swapped in by
/// two renames and the old one, private keys included, is removed. An
/// interrupted rotation is settled first.
pub fn rotate(cfg: &Config, days: u32) -> Result<serde_json::Value, String> {
    let dir = profile_dir(cfg);
    let interrupted = settle(&dir)?;
    if !dir.join("adapter.sha256").is_file() {
        return Err(format!(
            "{} holds no credential profile; run provision first",
            dir.display()
        ));
    }
    let mut retired_pins = pins_in(&dir);
    retired_pins.extend(pins_in(&dir.join(PREVIOUS)));
    let next = beside(&dir, ".next");
    let retired = beside(&dir, ".retired");
    let mut out = match generate(cfg, &next, days, None) {
        Ok(out) => out,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&next);
            return Err(e);
        }
    };
    std::fs::rename(&dir, &retired).map_err(io(&dir))?;
    if let Err(e) = std::fs::rename(&next, &dir) {
        // Put the old profile back: nothing was rotated.
        let _ = std::fs::rename(&retired, &dir);
        return Err(format!("{}: {e}", next.display()));
    }
    sync_parent(&dir)?;
    std::fs::remove_dir_all(&retired).map_err(io(&retired))?;
    sync_parent(&dir)?;
    // The new adapter files carry the profile's final path.
    out["adapterFiles"] = dir.join("adapter").display().to_string().into();
    out["retiredAdapterSha256"] = retired_pins.into();
    if let Some(how) = interrupted {
        out["interruptedRotation"] = how.into();
    }
    Ok(out)
}

/// Make renames in the directory that holds `dir` durable (Unix).
pub fn sync_parent(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    if let Some(parent) = dir.parent() {
        std::fs::File::open(parent)
            .and_then(|f| f.sync_all())
            .map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// The server cfg that hands fsx_core its credential. FXServer splits a
/// line at `;` even inside a `#` comment, so no comment may contain one.
fn adapter_cfg(bundle_b64: &str) -> String {
    format!(
        "# FSX adapter credential for fsx_core. Contains a private key.\n\
         # Plain `set`, never `setr` or `sets`: the value is not replicated or published.\n\
         # fsx_core reads it once and overwrites it. Exec this file again before restarting fsx_core.\n\
         set {CONVAR} \"{bundle_b64}\"\n\
         add_convar_permission fsx_core read {CONVAR}\n"
    )
}
