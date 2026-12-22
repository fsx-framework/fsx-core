// SPDX-License-Identifier: GPL-3.0-only
//! TLS 1.3 with mutual authentication on loopback.
//!
//! The adapter must present a certificate that chains directly to the
//! installation root, carries the client-auth usage, names
//! `adapter.<world>.fsx.invalid` and matches a configured SHA-256 pin. No
//! session resumption, early data or fallback.

use crate::config::Config;
use crate::credentials::{adapter_name, core_name, profile_dir, sha256};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerifier};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{NoServerSessionStorage, WebPkiClientVerifier};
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

fn not_after(der: &CertificateDer<'_>) -> Result<i64, String> {
    let (_, cert) = x509_parser::parse_x509_certificate(der.as_ref())
        .map_err(|_| "certificate: cannot parse validity".to_string())?;
    Ok(cert.validity().not_after.timestamp())
}

/// The *ring* provider is deprecated upstream only because it lacks
/// post-quantum key exchange. FiveM's embedded Node 22 links OpenSSL 3.0,
/// which cannot negotiate those groups either, and this link never leaves
/// loopback. Revisit with the D5 transport decision.
#[allow(deprecated)]
pub fn provider() -> Arc<rustls::crypto::CryptoProvider> {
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
    let dir = profile_dir(cfg);
    let ca = one_cert(&dir.join("ca.pem"), "ca")?;
    let cert = one_cert(&dir.join("core.pem"), "core certificate")?;
    let key_path = dir.join("core.key.pem");
    check_key_permissions(&key_path)?;
    let key = PrivateKeyDer::from_pem_file(&key_path)
        .map_err(|e| format!("core key: cannot read {}: {e}", key_path.display()))?;
    let pins = pins(&dir.join("adapter.sha256"))?;
    let name = core_name(cfg.world.as_str());
    let server = ServerName::try_from(name.clone()).map_err(|e| format!("world: {e}"))?;
    rustls::client::WebPkiServerVerifier::builder_with_provider(roots(&ca)?, provider())
        .build()
        .map_err(|e| format!("ca: {e}"))?
        .verify_server_cert(&cert, &[], &server, &[], UnixTime::now())
        .map_err(|e| format!("core certificate: not valid for {name} under this root: {e}"))?;
    let now = UnixTime::now().as_secs() as i64;
    let expires = not_after(&ca)?.min(not_after(&cert)?);
    Ok(Credentials {
        ca,
        cert,
        key,
        pins,
        days_left: (expires - now).div_euclid(86_400),
    })
}

#[derive(Debug)]
struct AdapterVerifier {
    inner: Arc<dyn ClientCertVerifier>,
    root: CertificateDer<'static>,
    name: ServerName<'static>,
    allowed: Vec<[u8; 32]>,
}

impl ClientCertVerifier for AdapterVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.inner.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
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
            .verify_is_valid_for_subject_name(&self.name)
            .map_err(|_| Error::InvalidCertificate(CertificateError::NotValidForName))?;
        if !self.allowed.contains(&sha256(end_entity.as_ref())) {
            return Err(Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ));
        }
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

pub fn server_config(cfg: &Config, creds: Credentials) -> Result<Arc<ServerConfig>, String> {
    let provider = provider();
    let inner = WebPkiClientVerifier::builder_with_provider(roots(&creds.ca)?, provider.clone())
        .build()
        .map_err(|e| format!("ca: {e}"))?;
    let verifier = AdapterVerifier {
        inner,
        root: creds.ca.clone(),
        name: ServerName::try_from(adapter_name(cfg.world.as_str()))
            .map_err(|e| format!("world: {e}"))?,
        allowed: creds.pins,
    };
    let mut server = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("tls: {e}"))?
        .with_client_cert_verifier(Arc::new(verifier))
        .with_single_cert(vec![creds.cert], creds.key)
        .map_err(|e| format!("cert and key: {e}"))?;
    server.alpn_protocols = vec![ALPN.to_vec()];
    server.session_storage = Arc::new(NoServerSessionStorage {});
    server.send_tls13_tickets = 0;
    server.max_early_data_size = 0;
    Ok(Arc::new(server))
}
