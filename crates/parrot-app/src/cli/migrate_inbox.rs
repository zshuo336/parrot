// SPDX-License-Identifier: AGPL-3.0-only
use super::{effective_config, next_path, plan, AppManifest, Error, LocalNodeTopology};
use crate::durable::inbox::{InboxConfig, InboxHandler, FACTORY};
use crate::manifest::ArtifactRef;
use parrot_remote::durable::InboxLimits;
use std::ffi::OsString;

const USAGE: &str =
    "usage: parrot-app migrate-inbox --manifest <target-manifest> --component <name>";

pub(super) async fn execute(mut args: impl Iterator<Item = OsString>) -> Result<(), Error> {
    let (mut manifest, mut component) = (None, None);
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--manifest") if manifest.is_none() => {
                manifest = Some(next_path(&mut args, "--manifest")?)
            }
            Some("--component") if component.is_none() => {
                component = Some(args.next().ok_or(USAGE)?.into_string().map_err(|_| USAGE)?)
            }
            _ => return Err(USAGE.into()),
        }
    }
    let manifest = AppManifest::from_file(&manifest.ok_or(USAGE)?)?;
    let base = parrot_config::ParrotConfig::builder()
        .load_default_locations()?
        .with_fallback(
            parrot_config::ParrotConfig::builder()
                .remote_node_id("app-host")
                .remote_bind("127.0.0.1:19880"),
        );
    let resolved = effective_config(&manifest, &base)?;
    plan(&manifest, &LocalNodeTopology::from_resolved(&resolved))?;
    let spec = manifest
        .component(&component.ok_or(USAGE)?)
        .ok_or("unknown inbox component")?;
    if !matches!(&spec.artifact, ArtifactRef::Props { factory } if factory == FACTORY) {
        return Err("component requires a file-backed transactional inbox".into());
    }
    let config = InboxConfig::from_table(spec.config.as_ref())?;
    let handler = InboxHandler::named(&config.handler)?;
    let migration = handler
        .migration()?
        .ok_or("no state migration linked for target handler")?;
    let paths = spec.instance_paths()?;
    let [path] = paths.as_slice() else {
        return Err("expected one inbox instance".into());
    };
    let node = resolved
        .remote
        .node
        .node_id
        .ok_or("missing receiver node identity")?;
    let path = path.clone();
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
