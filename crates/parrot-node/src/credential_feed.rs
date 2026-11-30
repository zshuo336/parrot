// SPDX-License-Identifier: AGPL-3.0-only
//! Operator-selected provisioning endpoint. Its mTLS identity is independent
//! of the credentials used for Parrot traffic, including after revocation.
use parrot_config::RemoteSecurityResolved;
use parrot_node::{configuration::NodeSettings, runtime::NodeError};
use parrot_remote::{
    handshake::TopologyRole,
    tls::{CrlVersions, TlsConfig, MAX_TLS_PEM_BYTES},
};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{ErrorKind, Read},
    path::PathBuf,
    time::Duration,
};

pub struct Feed {
    client: Client,
    url: Url,
    pub interval: Duration,
    node: String,
    role: TopologyRole,
    directory: PathBuf,
    _writer: Option<File>,
    floor: Option<Watermark>,
    active: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone)]
struct Watermark {
    node: String,
    revision: u64,
    digest: [u8; 32],
    crls: CrlVersions,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    revision: u64,
    cert_pem: String,
    key_pem: String,
    ca_pem: String,
}

pub struct Update {
    pub credentials: TlsConfig,
    watermark: Watermark,
}

impl Feed {
    pub fn load(settings: &NodeSettings, read_only: bool) -> Result<Option<Self>, NodeError> {
        let interval = std::env::var_os("PARROT_TLS_FEED_INTERVAL_SECS");
        let directory = std::env::var_os("PARROT_TLS_FEED_STATE_DIR");
        let Some(url) = std::env::var_os("PARROT_TLS_FEED_URL") else {
            if interval.is_some() || directory.is_some() {
                return Err("credential feed options require PARROT_TLS_FEED_URL".into());
            }
            return Ok(None);
        };
        let RemoteSecurityResolved::MutualTls {
            cert_path,
            key_path,
            ca_path,
            ..
        } = &settings.resolved.remote.security
        else {
            return Err("credential feed requires mtls mode".into());
        };
        let url = Url::parse(url.to_str().ok_or("invalid credential feed URL")?)?;
        if url.scheme() != "https"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(
                "expected an HTTPS credential feed URL without userinfo, query or fragment".into(),
            );
        }
        let secs = match interval {
            Some(value) => value
                .to_str()
                .ok_or("invalid feed interval")?
                .parse::<u64>()?,
            None => 30,
        };
        if !(1..=3600).contains(&secs) {
            return Err("credential feed interval must be 1..=3600 seconds".into());
        }
        let bootstrap = TlsConfig::from_paths(cert_path, key_path, ca_path)?;
        let directory = PathBuf::from(
            directory
                .ok_or("credential feed requires an existing private PARROT_TLS_FEED_STATE_DIR")?,
        );
        let writer = if read_only {
            None
        } else {
            let file = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(directory.join("writer.lock"))?;
            file.try_lock()?;
            Some(file)
        };
        let node = settings
            .resolved
            .remote
            .node
            .node_id
            .clone()
            .ok_or("credential feed requires node identity")?;
        let floor = match File::open(directory.join("accepted.json")) {
            Ok(file) => {
                let limit = (3 * MAX_TLS_PEM_BYTES) as u64;
                if file.metadata()?.len() > limit {
                    return Err("credential watermark exceeds limit".into());
                }
                let record: Watermark = serde_json::from_reader(file.take(limit + 1))?;
                if record.node != node {
                    return Err("credential watermark belongs to another node".into());
                }
                Some(record)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let client = Client::builder()
            .use_preconfigured_tls(parrot_remote::tls::client_config(&bootstrap)?)
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .timeout(Duration::from_secs(5))
            .build()?;
        Ok(Some(Self {
            client,
            url,
            interval: Duration::from_secs(secs),
            node,
            role: settings.resolved.remote.node.topology_role.into(),
            directory,
            _writer: writer,
            floor,
            active: None,
        }))
    }

    pub async fn fetch(&self) -> Result<Option<Update>, NodeError> {
        let mut response = self.client.get(self.url.clone()).send().await?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(format!("credential feed returned {}", response.status()).into());
        }
        // JSON escaping adds overhead to the three individually bounded PEM fields.
        const LIMIT: usize = 4 * MAX_TLS_PEM_BYTES;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() > LIMIT - body.len() {
                return Err("credential feed response exceeds byte limit".into());
            }
            body.extend_from_slice(&chunk);
        }
        // Deserialization diagnostics can contain values from the private response.
        let bundle: Bundle =
            serde_json::from_slice(&body).map_err(|_| "invalid credential feed JSON")?;
        let mut hash = Sha256::new();
        for pem in [&bundle.cert_pem, &bundle.key_pem, &bundle.ca_pem] {
            if pem.is_empty() || pem.len() > MAX_TLS_PEM_BYTES {
                return Err("invalid credential feed PEM size".into());
            }
            hash.update((pem.len() as u64).to_be_bytes());
            hash.update(pem.as_bytes());
        }
        let digest = hash.finalize().into();
        if let Some(floor) = &self.floor {
            if bundle.revision < floor.revision
                || (bundle.revision == floor.revision && digest != floor.digest)
            {
                return Err("credential feed revision regressed or changed content".into());
            }
            if Some(bundle.revision) == self.active {
                return Ok(None);
            }
        }
        let credentials = TlsConfig {
            cert_pem: bundle.cert_pem.into_bytes(),
            key_pem: bundle.key_pem.into_bytes(),
            ca_pem: bundle.ca_pem.into_bytes(),
        }
        .require_crls()?;
        parrot_remote::tls::validate_replacement(&credentials, &self.node, self.role)?;
        let crls = credentials.crl_versions()?;
        if let Some(floor) = &self.floor {
            floor.crls.check_successor(&crls)?;
        }
        Ok(Some(Update {
            credentials,
            watermark: Watermark {
                node: self.node.clone(),
                revision: bundle.revision,
                digest,
                crls,
            },
        }))
    }

    // Commit the validated floor before admission with the new material. A crash
    // after rename can retry that exact revision. No private key is persisted.
    pub fn record(&mut self, update: &Update) -> Result<(), NodeError> {
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer(file.as_file_mut(), &update.watermark)?;
        file.as_file().sync_all()?;
        file.persist(self.directory.join("accepted.json"))?;
        self.floor = Some(update.watermark.clone());
        #[cfg(unix)]
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }

    pub fn accept(&mut self, update: &Update) {
        self.active = Some(update.watermark.revision);
        eprintln!(
            "[parrot-node] applied credential feed revision {}",
            update.watermark.revision
        );
    }
}
