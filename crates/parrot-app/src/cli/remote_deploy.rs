// SPDX-License-Identifier: AGPL-3.0-only
use super::{next_path, Error};
use crate::{
    assemble::DeployError,
    host::operator_policy::load_policy_file,
    orchestrator::{AppSupervisor, MemStateStore, ObservedNode, ReconcileAction, SystemClock},
    AppManifest, ApplicationLimits,
};
use parrot_remote::{LocalLookup, RemoteActorSystem, RemoteConfig, RemoteSecurity};
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::{collections::BTreeMap, ffi::OsString, sync::Arc, time::Duration};
#[cfg(unix)]
mod journal;
#[cfg(unix)]
mod quorum;

pub(super) struct Controller;

#[async_trait::async_trait]
impl LocalLookup for Controller {
    async fn lookup(&self, _: &str) -> Option<parrot_api::types::BoxedActorRef> {
        None
    }
}

const USAGE: &str = "usage: parrot-app deploy|stage|activate|retire --manifest <path> --config <controller-toml> --inventory <nodes-toml> (on Unix, activate requires --journal <directory> or --directory-journal <settings-toml> and accepts --release-routes <routes-toml>; activate --directory-journal also accepts --resume to finish a pending decision; stage and retire may also use a journal)";

async fn load_inventory(path: PathBuf) -> Result<BTreeMap<String, ObservedNode>, Error> {
    let inventory: BTreeMap<String, ObservedNode> =
        load_policy_file(path, "placement inventory", |text| {
            toml::from_str(text)
                .map_err(|e| DeployError::Config(format!("invalid placement inventory: {e}")))
        })
        .await?;
    if inventory.is_empty() || inventory.len() as u64 > ApplicationLimits::default().max_candidates
    {
        return Err("placement inventory is empty or exceeds the host candidate limit".into());
    }
    Ok(inventory)
}

#[cfg(unix)]
async fn open_journal(
    dir: PathBuf,
    manifest: &AppManifest,
    inventory: &BTreeMap<String, ObservedNode>,
    config: &RemoteConfig,
    staging: bool,
) -> Result<journal::Journal, Error> {
    use sha2::{Digest, Sha256};
    let RemoteSecurity::MutualTls { credentials, .. } = &config.security else {
        return Err("controller configuration requires mTLS".into());
    };
    let input = serde_json::to_vec(&(
        "parrot-stage-v1",
        manifest.to_toml()?,
        inventory,
        &config.node_id,
        Sha256::digest(&credentials.ca_pem).to_vec(),
    ))?;
    let plan = Sha256::digest(input).into();
    tokio::task::spawn_blocking(move || journal::Journal::open(dir, plan, staging)).await?
}

#[cfg(unix)]
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteIntent {
    manifest: String,
    inventory: BTreeMap<String, ObservedNode>,
    attempt: [u8; 16],
    generations: BTreeMap<String, [u8; 16]>,
    aliases: BTreeMap<String, String>,
}

#[cfg(unix)]
impl RouteIntent {
    fn into_routes(self) -> Result<crate::orchestrator::ReleaseRoutes, Error> {
        Ok(crate::orchestrator::ReleaseRoutes {
            supervisor: AppSupervisor::new(
                AppManifest::from_toml(&self.manifest)?,
                Arc::new(MemStateStore::default()),
                Arc::new(SystemClock),
            )?,
            inventory: self.inventory,
            attempt: self.attempt,
            generations: self.generations,
            aliases: self.aliases,
        })
    }
}

#[cfg(unix)]
async fn load_routes(
    path: &Path,
    config: &RemoteConfig,
) -> Result<(RouteIntent, journal::Journal), Error> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Spec {
        manifest: PathBuf,
        inventory: PathBuf,
        journal: PathBuf,
        aliases: BTreeMap<String, String>,
    }
    let spec: Spec = load_policy_file(path, "release routes", |text| {
        toml::from_str(text)
            .map_err(|e| DeployError::Config(format!("invalid release routes: {e}")))
    })
    .await?;
    if spec.aliases.is_empty() {
        return Err("release routes require at least one active alias".into());
    }
    let base = path.parent().ok_or("missing routes directory")?;
    let manifest = AppManifest::from_file(&base.join(spec.manifest))?;
    let inventory = load_inventory(base.join(spec.inventory)).await?;
    let journal = open_journal(
        base.join(spec.journal),
        &manifest,
        &inventory,
        config,
        false,
    )
    .await?;
    if journal.has_pending_activation() {
        return Err("target release has an unfinished wiring activation".into());
    }
    let generations = journal.confirmed_generations()?.clone();
    Ok((
        RouteIntent {
            manifest: manifest.to_toml()?,
            inventory,
            attempt: journal.attempt().0,
            generations,
            aliases: spec.aliases,
        },
        journal,
    ))
}

pub(super) enum Command {
    Deploy,
    Stage,
    #[cfg(unix)]
    Activate,
    Retire,
}

pub(super) async fn execute(
    mut args: impl Iterator<Item = OsString>,
    command: Command,
) -> Result<(), Error> {
    let (mut manifest, mut config, mut inventory) = (None, None, None);
    #[cfg(unix)]
    let mut journal_dir = None;
    #[cfg(unix)]
    let mut directory_journal = None;
    #[cfg(unix)]
    let mut routes_path = None;
    #[cfg(unix)]
    let mut resume = false;
    while let Some(flag) = args.next() {
        match flag.to_str() {
            #[cfg(unix)]
            Some("--release-routes")
                if matches!(command, Command::Activate) && routes_path.is_none() && !resume =>
            {
                routes_path = Some(next_path(&mut args, "--release-routes")?)
            }
            #[cfg(unix)]
            Some("--resume")
                if matches!(command, Command::Activate) && routes_path.is_none() && !resume =>
            {
                resume = true
            }
            #[cfg(unix)]
            Some("--journal")
                if !matches!(command, Command::Deploy)
                    && journal_dir.is_none()
                    && directory_journal.is_none() =>
            {
                journal_dir = Some(next_path(&mut args, "--journal")?)
            }
            #[cfg(unix)]
            Some("--directory-journal")
                if !matches!(command, Command::Deploy)
                    && directory_journal.is_none()
                    && journal_dir.is_none() =>
            {
                directory_journal = Some(next_path(&mut args, "--directory-journal")?)
            }
            Some("--manifest") if manifest.is_none() => {
                manifest = Some(next_path(&mut args, "--manifest")?)
            }
            Some("--config") if config.is_none() => {
                config = Some(next_path(&mut args, "--config")?)
            }
            Some("--inventory") if inventory.is_none() => {
                inventory = Some(next_path(&mut args, "--inventory")?)
            }
            _ => return Err(USAGE.into()),
        }
    }
    #[cfg(unix)]
    if resume && directory_journal.is_none() {
        return Err("--resume requires --directory-journal".into());
    }
    #[cfg(unix)]
    if matches!(command, Command::Activate) && journal_dir.is_none() && directory_journal.is_none()
    {
        return Err("activate requires --journal or --directory-journal".into());
    }
    let manifest = AppManifest::from_file(&manifest.ok_or(USAGE)?)?;
    let config = parrot_config::ParrotConfig::builder()
        .load_file(config.ok_or(USAGE)?)?
        .build()?;
    let inventory = load_inventory(inventory.ok_or(USAGE)?).await?;
    let config = RemoteConfig::from_resolved_async(&config, Duration::from_secs(10)).await?;
    if !matches!(config.security, RemoteSecurity::MutualTls { .. }) {
        return Err("controller configuration requires mTLS".into());
    }
    #[cfg(unix)]
    let (requested_routes, _target_journal) = match routes_path {
        Some(path) => {
            let (routes, guard) = load_routes(&path, &config).await?;
            (Some(routes), Some(guard))
        }
        None => (None, None),
    };
    #[cfg(unix)]
    let target_nodes = requested_routes.as_ref().map(|r| &r.inventory);
    #[cfg(not(unix))]
    let (resume, target_nodes) = (false, None);
    let seeds = config.seeds.clone();
    let controller = config.node_id.clone();
    let endpoints_for = |target: Option<&BTreeMap<String, ObservedNode>>| -> Result<_, Error> {
        let nodes: std::collections::BTreeSet<_> = inventory
            .keys()
            .chain(target.into_iter().flat_map(|v| v.keys()))
            .collect();
        let mut endpoints = BTreeMap::new();
        for seed in &seeds {
            if !seed.identity_is_explicit
                || seed.node_id == controller
                || !nodes.contains(&seed.node_id)
            {
                return Err("each seed must identify a remote inventory node explicitly".into());
            }
            endpoints
                .entry(seed.node_id.clone())
                .or_insert_with(Vec::new)
                .push(seed.clone());
        }
        if endpoints.len() != nodes.len() {
            return Err("each inventory node needs a configured seed".into());
        }
        Ok(endpoints)
    };
    let endpoints = if resume {
        None
    } else {
        Some(endpoints_for(target_nodes)?)
    };
    #[cfg(unix)]
    let mut journal = if let Some(dir) = journal_dir {
        Some(
            open_journal(
                dir,
                &manifest,
                &inventory,
                &config,
                matches!(command, Command::Stage),
            )
            .await?,
        )
    } else {
        None
    };
    #[cfg(unix)]
    if matches!(command, Command::Retire)
        && journal
            .as_ref()
            .is_some_and(journal::Journal::has_pending_activation)
    {
        return Err("finish the pending activation before retiring this release".into());
    }
    let mut supervisor = AppSupervisor::new(
        manifest,
        Arc::new(MemStateStore::default()),
        Arc::new(SystemClock),
    )?;
    let remote = RemoteActorSystem::new(config.with_seeds(vec![]), Arc::new(Controller))?;
    let outcome: Result<(), Error> = async {
        remote.start().await?;
        #[cfg(unix)]
        let election = if let Some(path) = directory_journal {
            let (replicated, election, epoch) =
                quorum::open(&path, &remote, supervisor.desired(), &inventory, &command).await?;
            journal = Some(replicated);
            Some((election, epoch))
        } else {
            None
        };
        // The election races a complete deployment, including its nested connection
        // and reconciliation futures. Keep that operation out of the select frame.
        let operation = Box::pin(async {
            #[cfg(unix)]
            let intent = if matches!(command, Command::Activate) {
                journal
                    .as_mut()
                    .ok_or("missing activation journal")?
                    .select_routes(requested_routes, resume)?
            } else {
                None
            };
            #[cfg(unix)]
            let target_nodes = intent.as_ref().map(|r| &r.inventory);
            let endpoints = match endpoints {
                Some(endpoints) => endpoints,
                None => endpoints_for(target_nodes)?,
            };
            #[cfg(unix)]
            let release = intent.map(RouteIntent::into_routes).transpose()?;
            for (node, addresses) in endpoints {
                let mut last_error = None;
                for address in addresses {
                    match tokio::time::timeout(Duration::from_secs(10), remote.connect(&address))
                        .await
                    {
                        Ok(Ok(())) => {
                            last_error = None;
                            break;
                        }
                        Ok(Err(error)) => last_error = Some(error.to_string()),
                        Err(_) => last_error = Some("connection timeout".into()),
                    }
                }
                if let Some(error) = last_error {
                    return Err(format!("connect to {node}: {error}").into());
                }
            }
            if matches!(command, Command::Stage) {
                #[cfg(unix)]
                let attempt = journal.as_ref().map(journal::Journal::attempt);
                #[cfg(not(unix))]
                let attempt = None;
                let _staged = supervisor
                    .stage_attempt(&remote, &inventory, attempt)
                    .await?;
                #[cfg(unix)]
                if let Some(journal) = &mut journal {
                    journal.confirm(_staged.generations).await?;
                }
                println!(
                    "staged candidate {} {}",
                    supervisor.desired().name,
                    supervisor.desired().version
                );
                return Ok(());
            }
            #[cfg(unix)]
            if matches!(command, Command::Activate) {
                let journal = journal.as_mut().ok_or("missing activation journal")?;
                let generations = journal.confirmed_generations()?.clone();
                let addresses = supervisor
                    .activate_with_journal(
                        &remote,
                        &inventory,
                        journal.attempt().0,
                        &generations,
                        Some(journal),
                        release.as_ref(),
                    )
                    .await?;
                let mut entries = BTreeMap::new();
                for (alias, binding) in &addresses {
                    let spec = supervisor
                        .desired()
                        .component(&binding.component)
                        .ok_or("unknown source in wiring receipt")?;
                    let peer = remote.component_peer(&binding.node)?;
                    match peer
                        .resolve_instance(supervisor.deploy_payload(spec)?, &binding.path)
                        .await
                    {
                        Ok(entry)
                            if generations.get(&binding.component) == Some(&entry.generation) =>
                        {
                            entries.insert(alias, entry);
                        }
                        Ok(_) => {
                            return Err(format!(
                                "{} changed during entrypoint resolution",
                                binding.component
                            )
                            .into())
                        }
                        Err(parrot_remote::RemoteError::AdminRejected {
                            code: parrot_remote::admin_v2::v2_err::COMPONENT_NOT_FOUND,
                            ..
                        }) => (),
                        Err(error) => return Err(error.into()),
                    }
                }
                journal.finish_activation().await?;
                println!("wiring {}", serde_json::to_string(&addresses)?);
                println!("entrypoints {}", serde_json::to_string(&entries)?);
                println!(
                    "activated candidate {} {}",
                    supervisor.desired().name,
                    supervisor.desired().version
                );
                return Ok(());
            }
            if matches!(command, Command::Retire) {
                #[cfg(unix)]
                if let Some(j) = &mut journal {
                    j.begin_retirement().await?;
                }
                #[cfg(unix)]
                let generations = journal
                    .as_ref()
                    .map(journal::Journal::confirmed_generations)
                    .transpose()?;
                #[cfg(not(unix))]
                let generations = None;
                let retired = supervisor
                    .retire_generations(&remote, &inventory, Duration::from_secs(5), generations)
                    .await?;
                for (component, node, count) in retired {
                    println!("retired {component} on {node} ({count} instances)");
                }
                println!(
                    "confirmed retirement for {} {}",
                    supervisor.desired().name,
                    supervisor.desired().version
                );
                return Ok(());
            }
            for _ in 0..=supervisor.desired().components.len() {
                let (pass, addresses) = supervisor
                    .reconcile_remote_with_wiring(&remote, &inventory)
                    .await?;
                if pass.converged {
                    if !addresses.is_empty() {
                        println!("wiring {}", serde_json::to_string(&addresses)?);
                    }
                    println!(
                        "confirmed desired components for {} {}",
                        supervisor.desired().name,
                        supervisor.desired().version
                    );
                    return Ok(());
                }
                let mut deployed = false;
                for action in &pass.actions {
                    if let ReconcileAction::Deploy { comp, node } = action {
                        println!("deployed {comp} on {node}");
                        deployed = true;
                    }
                }
                if !deployed {
                    return Err(format!("remote deployment pending: {:?}", pass.actions).into());
                }
            }
            Err("remote deployment did not stabilize within its dependency passes".into())
        });
        #[cfg(unix)]
        if let Some((mut election, epoch)) = election {
            return tokio::select! { biased;
                lost = super::inbox_authority::leadership_lost(&mut election, epoch) => lost,
                result = operation => result,
            };
        }
        operation.await
    }
    .await;
    let shutdown = remote.shutdown().await;
    outcome?;
    Ok(shutdown?)
}
