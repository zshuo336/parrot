// SPDX-License-Identifier: AGPL-3.0-only
use super::{next_path, remote_deploy::Controller, Error};
use crate::orchestrator::MirrorSupervisor;
use parrot_remote::{RemoteActorSystem, RemoteConfig};
use std::{ffi::OsString, sync::Arc, time::Duration};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Command {
    Prepare,
    Resume,
    Cancel,
    Inspect,
}
pub(super) async fn execute(
    mut args: impl Iterator<Item = OsString>,
    command: Command,
) -> Result<(), Error> {
    let usage = match command {
        Command::Prepare => "prepare-mirror-upgrade --directory <journal> --app <name> --config <controller.toml>",
        Command::Resume => "resume-mirror-upgrade --directory <journal> --app <name> --revision <prepared-revision>",
        Command::Cancel => "cancel-mirror-upgrade --directory <journal> --app <name> --revision <current-revision>",
        Command::Inspect => "inspect-mirror-upgrade --directory <journal> --app <name>",
    };
    let (mut directory, mut app, mut config, mut revision) = (None, None, None, None);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--directory") if directory.is_none() => {
                directory = Some(next_path(&mut args, "--directory")?)
            }
            Some("--app") if app.is_none() => {
                app = Some(args.next().ok_or(usage)?.into_string().map_err(|_| usage)?)
            }
            Some("--config") if command == Command::Prepare && config.is_none() => {
                config = Some(next_path(&mut args, "--config")?)
            }
            Some("--revision")
                if matches!(command, Command::Resume | Command::Cancel) && revision.is_none() =>
            {
                revision = Some(
                    args.next()
                        .ok_or(usage)?
                        .to_str()
                        .ok_or(usage)?
                        .parse::<u64>()?,
                )
            }
            _ => return Err(usage.into()),
        }
    }
    let directory = directory.ok_or(usage)?;
    let app = app.ok_or(usage)?;
    if command == Command::Inspect {
        println!("{}", MirrorSupervisor::inspect_upgrade(&directory, &app)?);
        return Ok(());
    }
    if matches!(command, Command::Resume | Command::Cancel) {
        let revision = revision.ok_or(usage)?;
        let resume = command == Command::Resume;
        MirrorSupervisor::release_upgrade(&directory, &app, revision, resume, Default::default())?;
        println!(
            "{}",
            serde_json::json!({"app":app,"resumed":resume,"cancelled":!resume,"held_revision":revision})
        );
        return Ok(());
    }
    let settings = parrot_config::ParrotConfig::builder()
        .load_file(config.ok_or(usage)?)?
        .build()?;
    let rpc = Duration::from_secs(10);
    let config = RemoteConfig::from_resolved_async(&settings, rpc).await?;
    let routes = config.seeds.clone();
    let remote = RemoteActorSystem::new(config.with_seeds(vec![]), Arc::new(Controller))?;
    remote.start().await?;
    let result = async {
        for address in routes {
            tokio::time::timeout(rpc, remote.connect(&address)).await??;
        }
        Ok::<_, Error>(
            MirrorSupervisor::prepare_upgrade(&directory, &app, &remote, Default::default())
                .await?,
        )
    }
    .await;
    let shutdown = remote.shutdown().await;
    let revision = result?;
    shutdown?;
    println!(
        "{}",
        serde_json::json!({"app":app,"prepared_revision":revision,"remaining_responsibilities":0})
    );
    Ok(())
}
