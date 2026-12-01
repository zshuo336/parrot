// SPDX-License-Identifier: AGPL-3.0-only
//! A single elected session reads and compare-and-swaps the cohort journal.
use super::{next_path, remote_deploy::Controller, Error};
use parrot_remote::{
    roles::directory::ownership::{
        OwnershipClusterClient, OwnershipCommand, OwnershipOutcome, OwnershipRejection,
        OwnershipStatus, MAX_VALUE_BYTES,
    },
    singleton::{SingletonElection, SingletonLeaseView},
    RemoteActorSystem, RemoteConfig, RemoteSecurity,
};
use serde_json::{json, Value};
use std::{ffi::OsString, io::Write, sync::Arc, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};

const RPC: Duration = Duration::from_secs(10);

fn reply(value: Value) -> Result<(), Error> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{}", serde_json::to_string(&value)?)?;
    out.flush()?;
    Ok(())
}

pub(super) async fn execute(mut args: impl Iterator<Item = OsString>) -> Result<(), Error> {
    let usage = "usage: inbox-authority --config <controller.toml> --group <directory group> --name <unique migration name>";
    let (mut config, mut group, mut name) = (None, None, None);
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--config") if config.is_none() => {
                config = Some(next_path(&mut args, "--config")?)
            }
            Some("--group") if group.is_none() => {
                group = Some(args.next().ok_or(usage)?.into_string().map_err(|_| usage)?)
            }
            Some("--name") if name.is_none() => {
                name = Some(args.next().ok_or(usage)?.into_string().map_err(|_| usage)?)
            }
            _ => return Err(usage.into()),
        }
    }
    let name = format!("inbox-cohort-{}", name.ok_or(usage)?);
    let group = group.ok_or(usage)?;
    let config = parrot_config::ParrotConfig::builder()
        .load_file(config.ok_or(usage)?)?
        .build()?;
    let config = RemoteConfig::from_resolved_async(&config, RPC).await?;
    if !matches!(config.security, RemoteSecurity::MutualTls { .. }) {
        return Err("inbox election requires authenticated Directory routes".into());
    }
    let routes = config.seeds.clone();
    let holder = config.node_id.clone();
    let remote = RemoteActorSystem::new(config.with_seeds(vec![]), Arc::new(Controller))?;
    remote.start().await?;
    let outcome = async {
        let directory = OwnershipClusterClient::new(remote.clone(), &group, routes.clone())?;
        let mut election = SingletonElection::start(remote.clone(), &group, routes, &name)?;
        let grant = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                if let Some(g) = election.current() {
                    return Ok::<_, Error>(g);
                }
                election.changed().await?;
            }
        })
        .await??;
        let view = election.view();
        let resource = format!("/singletons/{name}");
        let session = serve_journal(directory, &resource, &holder, &view, grant.epoch);
        tokio::select! {
            biased;
            result = leadership_lost(&mut election, grant.epoch) => result,
            result = session => result,
        }
    }
    .await;
    remote.shutdown().await?;
    outcome
}

// An idle command may have a participant request in flight. Once this grant
// lapses it must stop campaigning, even if no journal input ever arrives.
pub(super) async fn leadership_lost(
    election: &mut SingletonElection,
    epoch: u64,
) -> Result<(), Error> {
    while let Some(grant) = election.current().filter(|g| g.epoch == epoch) {
        tokio::select! {
            result = election.changed() => result?,
            _ = tokio::time::sleep_until(grant.expires_at.into()) => {}
        }
    }
    Err("cohort leadership lost".into())
}

fn journal_input() -> std::io::Result<Box<dyn AsyncRead + Unpin + Send>> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        // The coordinator leaves its pipe open during participant RPCs. A
        // blocking stdin read would keep Tokio alive after the session ends.
        let fd = std::io::stdin().as_fd().try_clone_to_owned()?;
        match tokio::net::unix::pipe::Receiver::from_owned_fd(fd) {
            Ok(pipe) => return Ok(Box::new(pipe)),
            Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => {}
            Err(err) => return Err(err),
        }
    }
    Ok(Box::new(tokio::io::stdin()))
}

async fn serve_journal(
    directory: OwnershipClusterClient,
    resource: &str,
    holder: &str,
    view: &SingletonLeaseView,
    epoch: u64,
) -> Result<(), Error> {
    let (mut register, initial) =
        ElectedRegister::load(directory, resource, holder, view.clone(), epoch).await?;
    let journal: Option<Value> = initial.map(|v| serde_json::from_slice(&v)).transpose()?;
    reply(json!({"epoch":epoch,"journal":journal,"max_value_bytes":MAX_VALUE_BYTES}))?;
    let mut reader = BufReader::new(journal_input()?);
    loop {
        let mut line = Vec::new();
        let count = (&mut reader)
            .take(MAX_VALUE_BYTES as u64 + 2)
            .read_until(b'\n', &mut line)
            .await?;
        if count == 0 {
            break;
        }
        if line.pop() != Some(b'\n') || line.len() > MAX_VALUE_BYTES {
            return Err("replicated cohort journal exceeds Directory register capacity".into());
        }
        let _: serde_json::Map<String, Value> = serde_json::from_slice(&line)?;
        let revision = register.save(line).await?;
        reply(json!({"saved":revision}))?;
    }
    Ok(())
}

pub(super) struct ElectedRegister {
    directory: OwnershipClusterClient,
    resource: String,
    holder: String,
    view: SingletonLeaseView,
    epoch: u64,
    revision: Option<u64>,
}

impl ElectedRegister {
    pub(super) fn current_epoch(&self) -> Result<u64, String> {
        self.view
            .current()
            .filter(|grant| grant.epoch == self.epoch)
            .map(|grant| grant.epoch)
            .ok_or_else(|| "cohort leadership lost".into())
    }
    pub(super) fn confirm_wiring_lease(&self) -> Result<(), String> {
        let grant = self
            .view
            .current()
            .filter(|g| g.epoch == self.epoch)
            .ok_or("cohort leadership lost")?;
        if grant
            .expires_at
            .saturating_duration_since(std::time::Instant::now())
            < parrot_remote::admin_v2::WIRING_MIN_REMAINING_LEASE
        {
            return Err("insufficient remaining release lease for host permit".into());
        }
        Ok(())
    }
    pub(super) async fn load(
        directory: OwnershipClusterClient,
        resource: &str,
        holder: &str,
        view: SingletonLeaseView,
        epoch: u64,
    ) -> Result<(Self, Option<Vec<u8>>), Error> {
        let OwnershipStatus::Applied {
            outcome:
                OwnershipOutcome::ValueObserved {
                    ownership: Some(owner),
                    value,
                },
            ..
        } = directory.read_value(resource, RPC).await?
        else {
            return Err("missing cohort authority".into());
        };
        let grant = view
            .current()
            .filter(|g| g.epoch == epoch)
            .ok_or("cohort leadership lost")?;
        if owner.holder.as_deref() != Some(holder)
            || !(epoch..=grant.revision).contains(&owner.generation)
        {
            return Err("cohort authority changed during election".into());
        }
        let revision = value.as_ref().map(|v| v.revision);
        Ok((
            Self {
                directory,
                resource: resource.into(),
                holder: holder.into(),
                view,
                epoch,
                revision,
            },
            value.map(|v| v.value.to_vec()),
        ))
    }
    pub(super) async fn save(&mut self, line: Vec<u8>) -> Result<u64, Error> {
        if line.len() > MAX_VALUE_BYTES {
            return Err("journal exceeds Directory register capacity".into());
        }
        let directory = &self.directory;
        let resource = self.resource.as_str();
        let holder = self.holder.as_str();
        let epoch = self.epoch;
        let revision = self.revision;
        let current = || {
            self.view
                .current()
                .filter(|g| g.epoch == epoch)
                .ok_or("cohort leadership lost")
        };
        current()?;
        if let Some(prior) = revision {
            directory.retire_write_windows(resource, prior, RPC).await?;
        }
        let window = revision
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("journal revision exhausted")?;
        let value = tokio::time::timeout(RPC, async {
            loop {
                let command = OwnershipCommand::WriteValue {
                    resource: resource.to_owned(),
                    generation: current()?.revision,
                    expected_revision: revision,
                    value: line.clone(),
                };
                let status = directory
                    .write_in_window(window, &uuid::Uuid::new_v4().to_string(), &command, RPC)
                    .await?;
                match status {
                    OwnershipStatus::Applied {
                        outcome: OwnershipOutcome::ValueChanged { value, .. },
                        ..
                    } => return Ok::<_, Error>(value),
                    OwnershipStatus::Applied {
                        outcome:
                            OwnershipOutcome::Rejected {
                                reason: OwnershipRejection::GenerationConflict,
                                current: Some(owner),
                            },
                        ..
                    } if owner.holder.as_deref() == Some(holder) && owner.generation >= epoch => {
                        // A renewal can commit between the local lease check and Raft apply.
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    other => return Err(format!("cohort journal write refused: {other:?}").into()),
                }
            }
        })
        .await??;
        current()?;
        self.revision = Some(value.revision);
        Ok(value.revision)
    }
}
