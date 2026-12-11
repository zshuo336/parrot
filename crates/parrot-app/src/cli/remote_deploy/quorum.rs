// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use crate::cli::inbox_authority::ElectedRegister;
use parrot_remote::{
    roles::directory::ownership::OwnershipClusterClient, singleton::SingletonElection,
};
use sha2::{Digest, Sha256};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    group: String,
    name: String,
    voters: Vec<String>,
}

pub(super) async fn open(
    path: &Path,
    remote: &Arc<RemoteActorSystem>,
    manifest: &AppManifest,
    inventory: &BTreeMap<String, ObservedNode>,
    command: &Command,
) -> Result<(journal::Journal, SingletonElection, u64), Error> {
    let settings: Settings = load_policy_file(path, "Directory release journal", |text| {
        toml::from_str(text)
            .map_err(|e| DeployError::Config(format!("invalid Directory journal: {e}")))
    })
    .await?;
    if settings.name.is_empty() {
        return Err("missing Directory release name".into());
    }
    let name = format!("release-{}", settings.name);
    let routes = settings
        .voters
        .iter()
        .map(|s| s.parse())
        .collect::<Result<Vec<_>, _>>()?;
    let RemoteSecurity::MutualTls { credentials, .. } = &remote.config.security else {
        return Err("Directory release requires mTLS".into());
    };
    let plan = Sha256::digest(serde_json::to_vec(&(
        "parrot-directory-release-v1",
        &settings.group,
        &name,
        manifest.to_toml()?,
        inventory,
        Sha256::digest(&credentials.ca_pem).to_vec(),
    ))?)
    .into();
    let directory = OwnershipClusterClient::new(remote.clone(), &settings.group, routes.clone())?;
    let mut election = SingletonElection::start(remote.clone(), &settings.group, routes, &name)?;
    let epoch = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Some(g) = election.current() {
                return Ok::<_, Error>(g.epoch);
            }
            election.changed().await?;
        }
    })
    .await??;
    let (register, bytes) = ElectedRegister::load(
        directory,
        &format!("/singletons/{name}"),
        &remote.config.node_id,
        election.view(),
        epoch,
    )
    .await?;
    let journal = journal::Journal::replicated(register, bytes, plan, manifest, command).await?;
    Ok((journal, election, epoch))
}
