// SPDX-License-Identifier: AGPL-3.0-only
use super::{effective_config, next_path, plan, AppManifest, Error, LocalNodeTopology};
use crate::durable::inbox::{InboxConfig, InboxHandler, FACTORY};
use crate::manifest::ArtifactRef;
use parrot_remote::durable::InboxLimits;
use parrot_remote::durable::{inbox_transfer, InboxStateMigration};
use std::ffi::OsString;

const USAGE: &str =
    "usage: parrot-app migrate-inbox --manifest <manifest> --component <name> [--prepare | --seal-for <ticket> | --receive <snapshot> --receipt <seal-receipt>]";

pub(super) async fn execute(mut args: impl Iterator<Item = OsString>) -> Result<(), Error> {
    let (mut manifest, mut component) = (None, None);
    let (mut prepare, mut seal, mut receive, mut receipt) = (false, None, None, None);
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--prepare") if !prepare => prepare = true,
            Some("--seal-for") if seal.is_none() => {
                seal = Some(
                    args.next()
                        .ok_or(USAGE)?
                        .into_string()
                        .map_err(|_| USAGE)?
                        .parse::<uuid::Uuid>()?,
                )
            }
            Some("--receive") if receive.is_none() => {
                receive = Some(next_path(&mut args, "--receive")?)
            }
            Some("--receipt") if receipt.is_none() => {
                receipt = Some(args.next().ok_or(USAGE)?.into_string().map_err(|_| USAGE)?)
            }
            Some("--manifest") if manifest.is_none() => {
                manifest = Some(next_path(&mut args, "--manifest")?)
            }
            Some("--component") if component.is_none() => {
                component = Some(args.next().ok_or(USAGE)?.into_string().map_err(|_| USAGE)?)
            }
            _ => return Err(USAGE.into()),
        }
    }
    if usize::from(prepare) + usize::from(seal.is_some()) + usize::from(receive.is_some()) > 1
        || receive.is_some() != receipt.is_some()
    {
        return Err(USAGE.into());
    }
    let manifest = AppManifest::from_file(&manifest.ok_or(USAGE)?)?;
    let node = receiver_node(&manifest)?;
    let spec = manifest
        .component(&component.ok_or(USAGE)?)
        .ok_or("unknown inbox component")?;
    if !matches!(&spec.artifact, ArtifactRef::Props { factory } if factory == FACTORY) {
        return Err("component requires a file-backed transactional inbox".into());
    }
    let config = InboxConfig::from_table(spec.config.as_ref())?;
    let handler = InboxHandler::named(&config.handler)?;
    let paths = spec.instance_paths()?;
    let [path] = paths.as_slice() else {
        return Err("expected one inbox instance".into());
    };
    let path = path.clone();
    if prepare {
        let ticket =
            tokio::task::spawn_blocking(move || inbox_transfer::prepare(&config.directory))
                .await??;
        println!("ticket {ticket}");
        return Ok(());
    }
    if let Some(ticket) = seal {
        let (snapshot, receipt) = tokio::task::spawn_blocking(move || {
            inbox_transfer::seal(
                &config.directory,
                ticket,
                &node,
                &path,
                InboxLimits::default(),
            )
        })
        .await??;
        println!("snapshot {}", snapshot.display());
        println!("receipt {receipt}");
        return Ok(());
    }
    if let (Some(input), Some(receipt)) = (receive, receipt) {
        let schema = receive_schema(handler)?;
        let revision = tokio::task::spawn_blocking(move || {
            inbox_transfer::receive(
                &config.directory,
                &input,
                &receipt,
                &node,
                &path,
                schema,
                InboxLimits::default(),
            )
        })
        .await??;
        println!(
            "received inbox {} at delivery revision {revision}",
            spec.name
        );
        return Ok(());
    }
    let migration = handler
        .migration()?
        .ok_or("no state migration linked for target handler")?;
    let revision = tokio::task::spawn_blocking(move || {
        migration.migrate_existing(&config.directory, &node, &path, InboxLimits::default())
    })
    .await??;
    println!(
        "confirmed inbox {} for {} {} at delivery revision {revision}",
        spec.name, manifest.name, manifest.version
    );
    Ok(())
}

pub(super) fn receiver_node(manifest: &AppManifest) -> Result<String, Error> {
    let base = parrot_config::ParrotConfig::builder()
        .load_default_locations()?
        .with_fallback(
            parrot_config::ParrotConfig::builder()
                .remote_node_id("app-host")
                .remote_bind("127.0.0.1:19880"),
        );
    let resolved = effective_config(manifest, &base)?;
    plan(manifest, &LocalNodeTopology::from_resolved(&resolved))?;
    Ok(resolved
        .remote
        .node
        .node_id
        .ok_or("missing receiver node identity")?)
}

pub(super) fn receive_schema(handler: &InboxHandler) -> Result<InboxStateMigration, Error> {
    Ok(handler.migration()?.unwrap_or(InboxStateMigration {
        validate: handler.validate_state,
        convert: |_| Err("no state migration linked for target handler".into()),
    }))
}
