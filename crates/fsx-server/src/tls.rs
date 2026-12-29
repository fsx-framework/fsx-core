// SPDX-License-Identifier: GPL-3.0-only
//! TLS 1.3 with mutual authentication on loopback.
//!
//! The adapter must present a certificate that chains directly to the
//! installation root, carries the client-auth usage, names
//! `adapter.<world>.fsx.invalid` and matches a configured SHA-256 pin. No
//! session resumption, early data or fallback.
//!
//! After a renewal the core trusts the adapters of two profiles, each under
//! its own root. It shows the certificate of the older one while that is
//! valid, since an adapter of either profile trusts that root, and its own
//! after that.

use crate::config::Config;
use crate::credentials::{PREVIOUS, adapter_name, core_name, profile_dir, sha256};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{
    ClientHello, NoServerSessionStorage, ResolvesServerCert, WebPkiClientVerifier,
};
use rustls::sign::CertifiedKey;
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, Error, RootCertStore, ServerConfig,
    SignatureScheme,
};
use std::path::Path;
use std::sync::Arc;

pub const ALPN: &[u8] = b"fsx/1";

#[derive(Debug)]
pub struct Credentials {
    pub ca: CertificateDer<'static>,
    pub cert: CertificateDer<'static>,
    pub key: PrivateKeyDer<'static>,
    pub pins: Vec<[u8; 32]>,
    /// The first and the last second the core certificate is valid.
    pub life: (i64, i64),
    /// Days until the earlier of the root and core certificate expiries.
    pub days_left: i64,
}

fn one_cert(path: &Path, what: &str) -> Result<CertificateDer<'static>, String> {
    let mut certs = CertificateDer::pem_file_iter(path)
        .map_err(|e| format!("{what}: cannot read {}: {e}", path.display()))?;
    let first = certs
        .next()
        .ok_or_else(|| format!("{what}: no certificate in {}", path.display()))?
        .map_err(|e| format!("{what}: invalid PEM: {e}"))?;
    if certs.next().is_some() {
        return Err(format!("{what}: expected exactly one certificate"));
    }
    Ok(first)
}

/// Refuse a private key that other local accounts can read.
#[cfg(unix)]
pub fn check_key_permissions(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)
        .map_err(|e| format!("key: {e}"))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(format!(
            "key: {} is accessible to group or others (mode {:o}); restrict it to the service account",
            path.display(),
            mode & 0o777
        ));
    }
    Ok(())
}

/// Windows access control is not inspected yet; record the ACL per host.
#[cfg(not(unix))]
pub fn check_key_permissions(_: &Path) -> Result<(), String> {
    Ok(())
}

/// The first and the last second a certificate is valid.
fn validity(der: &CertificateDer<'_>) -> Result<(i64, i64), String> {
    let (_, cert) = x509_parser::parse_x509_certificate(der.as_ref())
        .map_err(|_| "certificate: cannot parse validity".to_string())?;
    let v = cert.validity();
    Ok((v.not_before.timestamp(), v.not_after.timestamp()))
}

/// The time in which both certificates of the profile in `dir` are valid.
pub fn lifetime(dir: &Path) -> Result<(i64, i64), String> {
    let ca = validity(&one_cert(&dir.join("ca.pem"), "ca")?)?;
    let core = validity(&one_cert(&dir.join("core.pem"), "core certificate")?)?;
    Ok((ca.0.max(core.0), ca.1.min(core.1)))
}

/// Whole days until `end`, below zero once it is over.
fn days_until(end: i64) -> i64 {
    (end - UnixTime::now().as_secs() as i64).div_euclid(86_400)
}

/// [`Credentials::days_left`] of the profile in `dir`, also when it ran out.
pub fn days_left(dir: &Path) -> Option<i64> {
    lifetime(dir).ok().map(|(_, end)| days_until(end))
}

/// The *ring* provider is deprecated upstream only because it lacks
/// post-quantum key exchange. FiveM's embedded Node 22 links OpenSSL 3.0,
/// which cannot negotiate those groups either, and this link never leaves
/// loopback.
#[allow(deprecated)]
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn roots(ca: &CertificateDer<'static>) -> Result<Arc<RootCertStore>, String> {
    let mut roots = RootCertStore::empty();
    roots.add(ca.clone()).map_err(|e| format!("ca: {e}"))?;
    Ok(Arc::new(roots))
}

fn pins(path: &Path) -> Result<Vec<[u8; 32]>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("adapter pins: cannot read {}: {e}", path.display()))?;
    let mut out = Vec::new();
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        if line.len() != 64 || !line.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err("adapter pins: each line must be 64 lowercase hex digits".into());
        }
        let mut pin = [0u8; 32];
        for (i, chunk) in line.as_bytes().chunks(2).enumerate() {
            let pair = std::str::from_utf8(chunk).map_err(|_| "adapter pins: not ASCII")?;
            pin[i] = u8::from_str_radix(pair, 16).map_err(|_| "adapter pins: not hex")?;
        }
        out.push(pin);
    }
    if out.is_empty() {
        return Err("adapter pins: no adapter is authorized".into());
    }
    Ok(out)
}

/// Load the profile and check that the core certificate is currently valid
/// for this world's server identity.
pub fn load(cfg: &Config) -> Result<Credentials, String> {
    let creds = load_dir(&profile_dir(cfg))?;
    let name = core_name(cfg.world.as_str());
    let server = ServerName::try_from(name.clone()).map_err(|e| format!("world: {e}"))?;
    rustls::client::WebPkiServerVerifier::builder_with_provider(roots(&creds.ca)?, provider())
        .build()
        .map_err(|e| format!("ca: {e}"))?
        .verify_server_cert(&creds.cert, &[], &server, &[], UnixTime::now())
        .map_err(|e| format!("core certificate: not valid for {name} under this root: {e}"))?;
    Ok(creds)
}

/// The profile before the last renewal. Whether it is still valid is asked
/// at each handshake, so a clock that was wrong for a while does no harm.
pub fn load_previous(cfg: &Config) -> Result<Option<Credentials>, String> {
    let dir = profile_dir(cfg).join(PREVIOUS);
    if !dir.exists() {
        return Ok(None);
    }
    load_dir(&dir).map(Some)
}

fn load_dir(dir: &Path) -> Result<Credentials, String> {
    let ca = one_cert(&dir.join("ca.pem"), "ca")?;
    let cert = one_cert(&dir.join("core.pem"), "core certificate")?;
    let key_path = dir.join("core.key.pem");
    check_key_permissions(&key_path)?;
    let key = PrivateKeyDer::from_pem_file(&key_path)
        .map_err(|e| format!("core key: cannot read {}: {e}", key_path.display()))?;
    let pins = pins(&dir.join("adapter.sha256"))?;
    let life = lifetime(dir)?;
    Ok(Credentials {
        ca,
        cert,
        key,
        pins,
        life,
        days_left: days_until(life.1),
    })
}

/// The adapters of one profile: its root and its pins.
#[derive(Debug)]
struct Trust {
    inner: Arc<dyn ClientCertVerifier>,
    root: CertificateDer<'static>,
    allowed: Vec<[u8; 32]>,
}

impl Trust {
    fn new(creds: &Credentials, provider: Arc<CryptoProvider>) -> Result<Self, String> {
        let inner = WebPkiClientVerifier::builder_with_provider(roots(&creds.ca)?, provider)
            .build()
            .map_err(|e| format!("ca: {e}"))?;
        Ok(Self {
            inner,
            root: creds.ca.clone(),
            allowed: creds.pins.clone(),
        })
    }

    fn verify(
        &self,
        name: &ServerName<'_>,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<(), Error> {
        // The root signs adapter identities directly. OpenSSL clients append
        // the root itself to the chain; accept only that exact certificate
        // and verify as if no intermediates were sent.
        if intermediates
            .iter()
            .any(|c| c.as_ref() != self.root.as_ref())
        {
            return Err(Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ));
        }
        self.inner.verify_client_cert(end_entity, &[], now)?;
        webpki::EndEntityCert::try_from(end_entity)
            .map_err(|_| Error::InvalidCertificate(CertificateError::BadEncoding))?
            .verify_is_valid_for_subject_name(name)
            .map_err(|_| Error::InvalidCertificate(CertificateError::NotValidForName))?;
        if !self.allowed.contains(&sha256(end_entity.as_ref())) {
            return Err(Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
struct AdapterVerifier {
    name: ServerName<'static>,
    current: Trust,
    previous: Option<Trust>,
    hints: Vec<DistinguishedName>,
}

impl ClientCertVerifier for AdapterVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &self.hints
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        self.current
            .verify(&self.name, end_entity, intermediates, now)
            .or_else(|refused| match &self.previous {
                Some(p) => p.verify(&self.name, end_entity, intermediates, now),
                None => Err(refused),
            })?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.current
            .inner
            .verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.current
            .inner
            .verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.current.inner.supported_verify_schemes()
    }
}

/// Shows the certificate of the previous profile while it is valid.
#[derive(Debug)]
struct ByTime {
    current: Arc<CertifiedKey>,
    previous: Option<((i64, i64), Arc<CertifiedKey>)>,
}

impl ResolvesServerCert for ByTime {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let now = UnixTime::now().as_secs() as i64;
        match &self.previous {
            Some(((from, to), key)) if (*from..*to).contains(&now) => Some(key.clone()),
            _ => Some(self.current.clone()),
        }
    }
}

fn certified(creds: Credentials, provider: &CryptoProvider) -> Result<Arc<CertifiedKey>, String> {
    CertifiedKey::from_der(vec![creds.cert], creds.key, provider)
        .map(Arc::new)
        .map_err(|e| format!("cert and key: {e}"))
}

/// The server side of the link for a profile and the one before it.
pub fn server_config(
    cfg: &Config,
    creds: Credentials,
    previous: Option<Credentials>,
) -> Result<Arc<ServerConfig>, String> {
    let provider = provider();
    let current = Trust::new(&creds, provider.clone())?;
    let before = match &previous {
        Some(p) => Some(Trust::new(p, provider.clone())?),
        None => None,
    };
    let verifier = AdapterVerifier {
        name: ServerName::try_from(adapter_name(cfg.world.as_str()))
            .map_err(|e| format!("world: {e}"))?,
        hints: std::iter::once(&current)
            .chain(&before)
            .flat_map(|t| t.inner.root_hint_subjects().iter().cloned())
            .collect(),
        current,
        previous: before,
    };
    let certs = ByTime {
        current: certified(creds, &provider)?,
        previous: match previous {
            Some(p) => Some((p.life, certified(p, &provider)?)),
            None => None,
        },
    };
    let mut server = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("tls: {e}"))?
        .with_client_cert_verifier(Arc::new(verifier))
        .with_cert_resolver(Arc::new(certs));
    server.alpn_protocols = vec![ALPN.to_vec()];
    server.session_storage = Arc::new(NoServerSessionStorage {});
    server.send_tls13_tickets = 0;
    server.max_early_data_size = 0;
    Ok(Arc::new(server))
}
