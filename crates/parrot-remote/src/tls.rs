//! mTLS helpers: tokio-rustls streams and leaf-subject CN identity checks.
//! Used by RemoteActorSystem TCP and QUIC when mutual TLS is configured.
//!
//! Callers supply a trusted CA bundle and node certificates (subject CN=node_id).
//! CA bundles may include signed CRLs for full-chain checks on new connections.

use rustls_pki_types::pem::{Error as PemError, PemObject};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc};

use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::rustls::pki_types::{
    CertificateDer, CertificateRevocationListDer, PrivateKeyDer, ServerName,
};
use tokio_rustls::rustls::server::WebPkiClientVerifier;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::TlsConnector;

use crate::error::RemoteError;
use tokio_util::sync::CancellationToken;

/// Both handshake directions always select the same credential generation.
pub(crate) struct LiveCredentials<T>(std::sync::RwLock<Arc<CredentialGeneration<T>>>);

pub(crate) struct CredentialGeneration<T> {
    pub(crate) crypto: T,
    pub(crate) retired: CancellationToken,
    crls: CrlVersions,
}

/// Public revocation watermarks, suitable for storing across process restarts.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CrlVersions(BTreeMap<String, CrlVersion>);

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct CrlVersion {
    issued: i64,
    number: Option<Vec<u8>>,
    content: [u8; 32],
}

impl CrlVersions {
    pub fn check_successor(&self, next: &Self) -> Result<(), RemoteError> {
        if self
            .0
            .iter()
            .all(|(issuer, old)| next.0.get(issuer).is_some_and(|new| old.permits(new)))
        {
            Ok(())
        } else {
            Err(RemoteError::Transport(
                "credential reload requires a current, consistent CRL for every previous issuer"
                    .into(),
            ))
        }
    }
}

impl CrlVersion {
    fn permits(&self, next: &Self) -> bool {
        if self.content == next.content {
            return true;
        }
        if next.issued < self.issued {
            return false;
        }
        match (&self.number, &next.number) {
            // Unsigned big-endian magnitudes, including RFC 5280's 20-byte integers.
            (Some(old), Some(new)) => (new.len(), new) > (old.len(), old),
            (Some(_), None) => false,
            (None, _) => next.issued > self.issued,
        }
    }
}

impl<T> CredentialGeneration<T> {
    pub(crate) async fn during_handshake<F: std::future::Future>(
        &self,
        work: F,
    ) -> Result<F::Output, RemoteError> {
        tokio::select! {
            biased;
            _ = self.retired.cancelled() => Err(RemoteError::Transport("TLS credentials retired during handshake".into())),
            result = work => Ok(result),
        }
    }
}

impl<T> LiveCredentials<T> {
    pub(crate) fn new(crypto: T, crls: CrlVersions) -> Self {
        Self(std::sync::RwLock::new(Arc::new(CredentialGeneration {
            crypto,
            retired: CancellationToken::new(),
            crls,
        })))
    }

    pub(crate) fn current(&self) -> Arc<CredentialGeneration<T>> {
        self.0.read().unwrap().clone()
    }

    pub(crate) fn replace(&self, crypto: T, crls: CrlVersions) -> Result<(), RemoteError> {
        let old = {
            let mut current = self.0.write().unwrap();
            current.crls.check_successor(&crls)?;
            std::mem::replace(
                &mut *current,
                Arc::new(CredentialGeneration {
                    crypto,
                    retired: CancellationToken::new(),
                    crls,
                }),
            )
        };
        old.retired.cancel();
        Ok(())
    }
}

/// Maximum encoded bytes per certificate chain, private key or CA bundle.
pub const MAX_TLS_PEM_BYTES: usize = 1024 * 1024;
/// Maximum certificates per chain or trust bundle, before root-store building.
pub const MAX_TLS_CERTIFICATES: usize = 64;

/// PEM material for the explicit TLS helper API.
#[derive(Clone)]
pub struct TlsConfig {
    pub cert_pem: Vec<u8>,
    pub key_pem: Vec<u8>,
    pub ca_pem: Vec<u8>,
}

impl TlsConfig {
    pub fn crl_versions(&self) -> Result<CrlVersions, RemoteError> {
        Ok(load_crls(&self.ca_pem)?.1)
    }
    /// Require a CRL in this credential snapshot before constructing a node.
    pub fn require_crls(self) -> Result<Self, RemoteError> {
        if self.crl_versions()?.0.is_empty() {
            return Err(RemoteError::Transport(
                "required X509 CRL missing from CA bundle".into(),
            ));
        }
        Ok(self)
    }

    /// Read regular files with bounded input. Symlinks to regular files are
    /// accepted so deployment tools can rotate credentials by replacing links.
    pub fn from_paths(cert_path: &str, key_path: &str, ca_path: &str) -> Result<Self, RemoteError> {
        Self::from_file_paths(cert_path.as_ref(), key_path.as_ref(), ca_path.as_ref())
    }

    pub fn from_file_paths(
        cert_path: &std::path::Path,
        key_path: &std::path::Path,
        ca_path: &std::path::Path,
    ) -> Result<Self, RemoteError> {
        Ok(Self {
            cert_pem: read_material(cert_path)?,
            key_pem: read_material(key_path)?,
            ca_pem: read_material(ca_path)?,
        })
    }

    fn validate_size(&self) -> Result<(), RemoteError> {
        for pem in [&self.cert_pem, &self.key_pem, &self.ca_pem] {
            check_material_size(pem.len() as u64)?;
        }
        Ok(())
    }
}

fn check_material_size(bytes: u64) -> Result<(), RemoteError> {
    if bytes > MAX_TLS_PEM_BYTES as u64 {
        return Err(RemoteError::Transport(format!(
            "TLS material limit: each PEM input must be at most {MAX_TLS_PEM_BYTES} bytes"
        )));
    }
    Ok(())
}

fn read_material(path: &std::path::Path) -> Result<Vec<u8>, RemoteError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Inspect the opened descriptor, without blocking on a FIFO writer or
        // introducing a stat/open race for symlink-based deployments.
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.open(path).map_err(|e| {
        RemoteError::Transport(format!("open TLS material {}: {e}", path.display()))
    })?;
    let metadata = file.metadata().map_err(|e| {
        RemoteError::Transport(format!("TLS material metadata {}: {e}", path.display()))
    })?;
    if !metadata.is_file() {
        return Err(RemoteError::Transport(
            "TLS material must be a regular file".into(),
        ));
    }
    check_material_size(metadata.len())?;
    read_material_bytes(file)
}

fn read_material_bytes(reader: impl std::io::Read) -> Result<Vec<u8>, RemoteError> {
    use std::io::Read;
    let mut bytes = Vec::new();
    reader
        .take(MAX_TLS_PEM_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| RemoteError::Transport(format!("read TLS material: {e}")))?;
    // A file growing after metadata inspection cannot bypass the read budget.
    check_material_size(bytes.len() as u64)?;
    Ok(bytes)
}

fn load_certs(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, RemoteError> {
    check_material_size(pem.len() as u64)?;
    let mut certs = Vec::new();
    for cert in CertificateDer::pem_slice_iter(pem) {
        if certs.len() == MAX_TLS_CERTIFICATES {
            return Err(RemoteError::Transport(format!(
                "TLS material limit: at most {MAX_TLS_CERTIFICATES} certificates per PEM bundle"
            )));
        }
        certs.push(cert.map_err(|e| RemoteError::Transport(format!("cert parse: {e}")))?);
    }
    if certs.is_empty() {
        return Err(RemoteError::Transport(
            "no certificates in PEM material".into(),
        ));
    }
    Ok(certs)
}

fn load_key(pem: &[u8]) -> Result<PrivateKeyDer<'static>, RemoteError> {
    check_material_size(pem.len() as u64)?;
    // Preserve first-key selection across PKCS1, PKCS8 and SEC1. Invalid key
    // material must not fall through to another key that happens to match.
    PrivateKeyDer::from_pem_slice(pem).map_err(|error| match error {
        PemError::NoItemsFound => RemoteError::Transport("no private key in pem".into()),
        other => RemoteError::Transport(format!("key parse: {other}")),
    })
}

fn load_crls(
    pem: &[u8],
) -> Result<(Vec<CertificateRevocationListDer<'static>>, CrlVersions), RemoteError> {
    check_material_size(pem.len() as u64)?;
    let mut versions = CrlVersions::default();
    let mut crls = Vec::new();
    for item in CertificateRevocationListDer::pem_slice_iter(pem) {
        if crls.len() == MAX_TLS_CERTIFICATES {
            return Err(RemoteError::Transport(
                "TLS material limit: too many CRLs".into(),
            ));
        }
        let der = item.map_err(|e| RemoteError::Transport(format!("CRL PEM: {e}")))?;
        let (rest, parsed) = x509_parser::parse_x509_crl(der.as_ref())
            .map_err(|e| RemoteError::Transport(format!("CRL DER: {e}")))?;
        let now = x509_parser::time::ASN1Time::now();
        if !rest.is_empty()
            || parsed.last_update() > now
            || !parsed.next_update().is_some_and(|next| next > now)
        {
            return Err(RemoteError::Transport(
                "invalid CRL encoding or validity interval".into(),
            ));
        }
        // WebPKI selects the first authoritative CRL. An older entry must
        // never shadow its replacement in the same credential snapshot.
        let version = CrlVersion {
            issued: parsed.last_update().timestamp(),
            number: parsed.crl_number().map(|number| number.to_bytes_be()),
            content: Sha256::digest(parsed.tbs_cert_list.as_ref()).into(),
        };
        if versions
            .0
            .insert(hex::encode(parsed.issuer().as_raw()), version)
            .is_some()
        {
            return Err(RemoteError::Transport(
                "expected one current full CRL per issuer".into(),
            ));
        }
        crls.push(der);
    }
    Ok((crls, versions))
}

fn trust_roots(pem: &[u8]) -> Result<Arc<rustls::RootCertStore>, RemoteError> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in load_certs(pem)? {
        roots
            .add(cert)
            .map_err(|e| RemoteError::Transport(format!("ca add: {e}")))?;
    }
    Ok(Arc::new(roots))
}

// Honor an explicitly installed provider. Otherwise select the already-enabled
// ring implementation locally; feature unification can enable multiple rustls
// backends, so relying on its implicit global selection would panic.
pub(crate) fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()))
}

/// server 侧 TLS acceptor（mTLS：要求客户端证书）。
pub fn server_config(cfg: &TlsConfig) -> Result<ServerConfig, RemoteError> {
    cfg.validate_size()?;
    let certs = load_certs(&cfg.cert_pem)?;
    let key = load_key(&cfg.key_pem)?;
    let roots = trust_roots(&cfg.ca_pem)?;
    let (crls, _) = load_crls(&cfg.ca_pem)?;
    let check_revocation = !crls.is_empty();
    let provider = crypto_provider();
    let verifier = WebPkiClientVerifier::builder_with_provider(roots, provider.clone())
        .with_crls(crls)
        .enforce_revocation_expiration()
        .build()
        .map_err(|e| RemoteError::Transport(format!("verifier: {e}")))?;
    let mut sc = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| RemoteError::Transport(format!("server TLS versions: {e}")))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs, key)
        .map_err(|e| RemoteError::Transport(format!("server cert: {e}")))?;
    if check_revocation {
        sc.send_tls13_tickets = 0;
        sc.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    }
    Ok(sc)
}

/// client 侧 connector（验证 server 证书链；本端证书 mTLS 呈递）。
pub fn client_config(cfg: &TlsConfig) -> Result<ClientConfig, RemoteError> {
    cfg.validate_size()?;
    let certs = load_certs(&cfg.cert_pem)?;
    let key = load_key(&cfg.key_pem)?;
    let provider = crypto_provider();
    let roots = trust_roots(&cfg.ca_pem)?;
    let (crls, _) = load_crls(&cfg.ca_pem)?;
    let check_revocation = !crls.is_empty();
    let verifier =
        rustls::client::WebPkiServerVerifier::builder_with_provider(roots, provider.clone())
            .with_crls(crls)
            .enforce_revocation_expiration()
            .build()
            .map_err(|e| RemoteError::Transport(format!("server verifier: {e}")))?;
    let mut cc = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| RemoteError::Transport(format!("client TLS versions: {e}")))?
        .with_webpki_verifier(verifier)
        .with_client_auth_cert(certs, key)
        .map_err(|e| RemoteError::Transport(format!("client cert: {e}")))?;
    if check_revocation {
        cc.resumption = rustls::client::Resumption::disabled();
    }
    Ok(cc)
}

/// Build a TCP acceptor that requires verified client certificates.
pub fn server_acceptor(cfg: &TlsConfig) -> Result<tokio_rustls::TlsAcceptor, RemoteError> {
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(server_config(
        cfg,
    )?)))
}
/// Build a TCP connector with CA verification and client authentication.
pub fn client_connector(cfg: &TlsConfig) -> Result<TlsConnector, RemoteError> {
    Ok(TlsConnector::from(Arc::new(client_config(cfg)?)))
}
/// Node IDs in mTLS mode must also be usable as the TLS server name/SAN.
pub(crate) fn validate_local_identity(cfg: &TlsConfig, node: &str) -> Result<(), RemoteError> {
    cfg.validate_size()?;
    server_name(node)?;
    verify_node_identity(&load_certs(&cfg.cert_pem)?, node)
}

fn server_name(node: &str) -> Result<ServerName<'static>, RemoteError> {
    ServerName::try_from(node.to_owned()).map_err(|e| {
        RemoteError::Transport(format!("mTLS node ID must be a valid TLS server name: {e}"))
    })
}

/// Preflight a replacement under the node's dual-purpose cluster PKI before
/// retiring healthy connections. The peer handshake still verifies its own chain.
pub fn validate_replacement(
    cfg: &TlsConfig,
    node: &str,
    role: crate::handshake::TopologyRole,
) -> Result<(), RemoteError> {
    cfg.validate_size()?;
    use rustls::client::danger::ServerCertVerifier;
    let certs = load_certs(&cfg.cert_pem)?;
    verify_node_role(&certs, node, role)?;
    let name = server_name(node)?;
    let roots = trust_roots(&cfg.ca_pem)?;
    let (crls, _) = load_crls(&cfg.ca_pem)?;
    let provider = crypto_provider();
    let now = rustls::pki_types::UnixTime::now();
    rustls::sign::CertifiedKey::from_der(certs.clone(), load_key(&cfg.key_pem)?, &provider)
        .map_err(|e| RemoteError::Transport(format!("replacement key: {e}")))?;
    // Local chain verification only consumes the CRLs on its selected path.
    // Preflight the signatures on other supplied issuer lists as well.
    if !crls.is_empty() {
        let anchors = load_certs(&cfg.ca_pem)?;
        let issuers = anchors
            .iter()
            .chain(&certs[1..])
            .map(|cert| {
                x509_parser::parse_x509_certificate(cert.as_ref())
                    .map(|(_, issuer)| issuer)
                    .map_err(|_| RemoteError::Transport("invalid CRL signer certificate".into()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        for der in &crls {
            let (_, crl) = x509_parser::parse_x509_crl(der.as_ref())
                .map_err(|_| RemoteError::Transport("invalid replacement CRL".into()))?;
            if !issuers.iter().any(|issuer| {
                issuer.subject().as_raw() == crl.issuer().as_raw()
                    && issuer.is_ca()
                    && issuer
                        .key_usage()
                        .is_ok_and(|usage| usage.is_none_or(|u| u.value.crl_sign()))
                    && crl.verify_signature(issuer.public_key()).is_ok()
            }) {
                return Err(RemoteError::Transport(
                    "missing or invalid replacement CRL signer".into(),
                ));
            }
        }
    }
    let error = |e: rustls::Error| RemoteError::Transport(format!("replacement leaf: {e}"));
    let server = rustls::client::WebPkiServerVerifier::builder_with_provider(
        roots.clone(),
        provider.clone(),
    )
    .with_crls(crls.clone())
    .enforce_revocation_expiration()
    .build()
    .map_err(|e| RemoteError::Transport(format!("replacement server verifier: {e}")))?;
    server
        .verify_server_cert(&certs[0], &certs[1..], &name, &[], now)
        .map_err(error)?;
    let client = WebPkiClientVerifier::builder_with_provider(roots, provider)
        .with_crls(crls)
        .enforce_revocation_expiration()
        .build()
        .map_err(|e| RemoteError::Transport(format!("replacement client verifier: {e}")))?;
    client
        .verify_client_cert(&certs[0], &certs[1..], now)
        .map_err(error)?;
    Ok(())
}

/// TCP 流 → TLS 流（connect 侧）。
pub async fn wrap_client<S>(
    connector: &TlsConnector,
    io: S,
    node_id: &str,
) -> Result<impl AsyncRead + AsyncWrite + Unpin, RemoteError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let name = ServerName::try_from(node_id.to_string())
        .map_err(|e| RemoteError::Transport(format!("node_id as ServerName: {e}")))?;
    let stream = connector
        .connect(name, io)
        .await
        .map_err(|e| RemoteError::Transport(format!("tls connect: {e}")))?;
    Ok(stream)
}

/// TCP 流 → TLS 流（accept 侧）。
pub async fn wrap_server<S>(
    acceptor: &tokio_rustls::TlsAcceptor,
    io: S,
) -> Result<impl AsyncRead + AsyncWrite + Unpin, RemoteError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let stream = acceptor
        .accept(io)
        .await
        .map_err(|e| RemoteError::Transport(format!("tls accept: {e}")))?;
    Ok(stream)
}

/// node_id ↔ 证书 CN 强绑定校验（握手完成后调；不匹配断连——防身份伪造）。
/// TLS 层已完成链验证；此处校验对端呈现证书的 CN == 握手 TLV node_id。
pub fn verify_node_identity(
    peer_certs: &[CertificateDer<'_>],
    claimed_node_id: &str,
) -> Result<(), RemoteError> {
    verify_node_role(
        peer_certs,
        claimed_node_id,
        crate::handshake::TopologyRole::Normal,
    )
}

/// Check the HELLO identity and topology role against the authenticated leaf.
/// Only the issuing CA can grant a privileged topology role.
pub fn verify_node_role(
    peer_certs: &[CertificateDer<'_>],
    claimed_node_id: &str,
    role: crate::handshake::TopologyRole,
) -> Result<(), RemoteError> {
    use crate::handshake::TopologyRole;
    let Some(cert) = peer_certs.first() else {
        return Err(RemoteError::Transport(
            "mTLS: peer presented no certificate".into(),
        ));
    };
    // Parse the certificate structure, not OID-shaped bytes anywhere in DER:
    // issuer, extensions and signatures cannot supply a leaf subject identity.
    let (remaining, parsed) = x509_parser::parse_x509_certificate(cert.as_ref())
        .map_err(|e| RemoteError::Transport(format!("mTLS: invalid certificate DER: {e}")))?;
    if !remaining.is_empty() {
        return Err(RemoteError::Transport(
            "mTLS: trailing certificate DER".into(),
        ));
    }
    let mut names = parsed.subject().iter_common_name();
    let name = names
        .next()
        .ok_or_else(|| RemoteError::Transport("mTLS: leaf subject has no CN".into()))?;
    if names.next().is_some() {
        return Err(RemoteError::Transport(
            "mTLS: ambiguous leaf subject CN".into(),
        ));
    }
    let cn = name
        .as_str()
        .map_err(|_| RemoteError::Transport("mTLS: invalid leaf subject CN string".into()))?;
    parrot_config::endpoint::validate_node_id(claimed_node_id)
        .map_err(|e| RemoteError::Transport(format!("mTLS: invalid claimed identity: {e}")))?;
    if cn != claimed_node_id {
        return Err(RemoteError::Transport(format!(
            "mTLS: node_id mismatch (cert CN={cn:?}, handshake={claimed_node_id:?})"
        )));
    }
    let required = match role {
        TopologyRole::Normal => return Ok(()),
        TopologyRole::Hub => "parrot-role:hub",
        TopologyRole::Border => "parrot-role:border",
        TopologyRole::Directory => "parrot-role:directory",
    };
    if parsed
        .subject()
        .iter_organizational_unit()
        .any(|ou| ou.as_str() == Ok(required))
    {
        Ok(())
    } else {
        Err(RemoteError::Handshake(format!(
            "mTLS: leaf certificate lacks topology grant {required}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn material_read_budget_also_bounds_growing_inputs() {
        use std::io::Read;
        struct Infinite {
            consumed: usize,
        }
        impl Read for Infinite {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                out.fill(b'x');
                self.consumed += out.len();
                Ok(out.len())
            }
        }
        let mut source = Infinite { consumed: 0 };
        let error = read_material_bytes(&mut source).unwrap_err().to_string();
        assert!(error.contains("TLS material limit"));
        assert_eq!(source.consumed, MAX_TLS_PEM_BYTES + 1);
        let exact = vec![b'x'; MAX_TLS_PEM_BYTES];
        assert_eq!(read_material_bytes(exact.as_slice()).unwrap(), exact);
    }

    // dev 材料：rcgen 自签 CA + 两节点证书（测试进程内生成）
    struct DevPki {
        node_a: Vec<u8>, // PEM cert
        node_a_key: Vec<u8>,
        node_b: Vec<u8>,
        node_b_key: Vec<u8>,
    }

    fn dev_pki() -> DevPki {
        // Self-signed fixtures here; tls_identity_contract also covers CA-issued leaves.
        let a = rcgen::generate_simple_self_signed(vec!["node-a".into()]).unwrap();
        let b = rcgen::generate_simple_self_signed(vec!["node-b".into()]).unwrap();
        DevPki {
            node_a: a.cert.pem().into_bytes(),
            node_a_key: a.signing_key.serialize_pem().into_bytes(),
            node_b: b.cert.pem().into_bytes(),
            node_b_key: b.signing_key.serialize_pem().into_bytes(),
        }
    }

    // tls_handshake_success：包 TCP 流 + 双向证书
    #[tokio::test]
    async fn tls_handshake_success() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let pki = dev_pki();
        // A→B：A 的 client 证书是 node-a；B 的 CA 信任…… dev 形态下 B 信任自己
        // （自签直连——验证 wrap 双路径通畅 + CN 提取）
        let cfg_b = TlsConfig {
            cert_pem: pki.node_b.clone(),
            key_pem: pki.node_b_key.clone(),
            ca_pem: pki.node_b.clone(), // 信任自签
        };
        let acceptor = server_acceptor(&cfg_b).unwrap();
        let (client_io, server_io) = tokio::io::duplex(8 * 1024);
        // client 用 B 自己的证书（dev 自签自证——链通过）
        let cfg_c = TlsConfig {
            cert_pem: pki.node_b.clone(),
            key_pem: pki.node_b_key.clone(),
            ca_pem: pki.node_b.clone(),
        };
        let connector = client_connector(&cfg_c).unwrap();
        let (server, client) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                wrap_server(&acceptor, server_io),
                wrap_client(&connector, client_io, "node-b")
            )
        })
        .await
        .expect("valid TLS handshake did not complete");
        server.unwrap();
        client.unwrap();
    }

    // tls_reject_bad_ca：client 不信任 server 证书 → 握手失败
    #[tokio::test]
    async fn tls_reject_bad_ca() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let pki = dev_pki();
        // server 用 node-b 证书；client 的 CA 是 node-a（不匹配）
        let cfg_b = TlsConfig {
            cert_pem: pki.node_b.clone(),
            key_pem: pki.node_b_key.clone(),
            ca_pem: pki.node_b.clone(),
        };
        let acceptor = server_acceptor(&cfg_b).unwrap();
        let (client_io, server_io) = tokio::io::duplex(8 * 1024);
        let bad_ca_cfg = TlsConfig {
            cert_pem: pki.node_a.clone(),
            key_pem: pki.node_a_key.clone(),
            ca_pem: pki.node_a.clone(), // 只信 node-a 链
        };
        let connector = client_connector(&bad_ca_cfg).unwrap();
        let (server, client) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                wrap_server(&acceptor, server_io),
                wrap_client(&connector, client_io, "node-b")
            )
        })
        .await
        .expect("bad CA handshake did not retire");
        assert!(client.is_err(), "bad CA must fail handshake");
        assert!(server.is_err(), "server must observe failed handshake");
    }

    /// 生成 CN=指定值的自签证书（rcgen param 显式 Subject）。
    fn cert_with_cn(cn: &str) -> CertificateDer<'static> {
        use rcgen::{CertificateParams, KeyPair};
        let mut params = CertificateParams::default();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, cn);
        let key = KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        cert.der().clone()
    }

    // tls_node_id_cn_mismatch：CN ≠ 握手 node_id → 断连（identity 校验函数）
    #[test]
    fn tls_node_id_cn_mismatch() {
        let der = cert_with_cn("node-real");
        // CN=node-real，声称 node-fake → 拒绝
        let err = verify_node_identity(&[der], "node-fake").unwrap_err();
        assert!(err.to_string().contains("mismatch"), "got {err:?}");
        // 匹配 → 通过
        let der2 = cert_with_cn("node-real");
        verify_node_identity(&[der2], "node-real").unwrap();
    }

    // 无证书呈现 → 拒绝
    #[test]
    fn tls_no_peer_cert_rejected() {
        assert!(verify_node_identity(&[], "x").is_err());
    }
}
