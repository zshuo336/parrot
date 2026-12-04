// SPDX-License-Identifier: AGPL-3.0-only
use super::{next_node, next_path, Error};
use crate::{assemble::effective_config, manifest::AppManifest};
use parrot_remote::{
    frame::MAX_FRAME_LEN, topology::TopologyMode, wire_protection::WirePair, LocalLookup,
    RemoteActorSystem, RemoteConfig,
};
use std::{ffi::OsString, io::Write, sync::Arc, time::Duration};

struct NoActors;
#[async_trait::async_trait]
impl LocalLookup for NoActors {
    async fn lookup(&self, _: &str) -> Option<parrot_api::types::BoxedActorRef> {
        None
    }
}

const USAGE: &str = "usage: routed-call <manifest> <hub-node> <actor-address> <binary-key-file> ask|tell <type-key> <payload-hex> [timeout-ms]";

pub(super) async fn execute(mut args: impl Iterator<Item = OsString>) -> Result<(), Error> {
    let manifest = next_path(&mut args, "routed-call manifest")?;
    let hub = next_node(&mut args, "routed-call hub")?;
    let address = args
        .next()
        .and_then(|a| a.into_string().ok())
        .ok_or(USAGE)?;
    let key_file = next_path(&mut args, "routed-call key")?;
    let tell = match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
        Some("tell") => true,
        Some("ask") => false,
        _ => return Err(USAGE.into()),
    };
    let kind = args
        .next()
        .and_then(|a| a.into_string().ok())
        .filter(|s| !s.is_empty())
        .ok_or(USAGE)?;
    let hex = args
        .next()
        .and_then(|a| a.into_string().ok())
        .ok_or(USAGE)?;
    if hex.len() > MAX_FRAME_LEN as usize * 2
        || !hex.len().is_multiple_of(2)
        || !hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("invalid encoded message hex or length".into());
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|n| u8::from_str_radix(&hex[n..n + 2], 16))
        .collect::<Result<Vec<_>, _>>()?;
    let millis = match args.next() {
        None => 5000,
        Some(value) => value.to_str().ok_or(USAGE)?.parse::<u64>()?,
    };
    if args.next().is_some() || !(1..=86_400_000).contains(&millis) {
        return Err(USAGE.into());
    }
    let timeout = Duration::from_millis(millis);
    let target =
        parrot_remote::node::node_of_path(&address).ok_or("expected a qualified target address")?;
    let manifest = AppManifest::from_file(&manifest)?;
    let cfg = effective_config(
        &manifest,
        &parrot_config::ParrotConfig::builder().load_default_locations()?,
    )?;
    let mut config = RemoteConfig::from_resolved_async(&cfg, timeout).await?;
    if config.topology.mode != TopologyMode::Hub
        || hub == target
        || hub == config.node_id
        || target == config.node_id
    {
        return Err("routed-call requires hub topology and distinct source, Hub and target".into());
    }
    let seeds: Vec<_> = config
        .seeds
        .iter()
        .filter(|s| s.identity_is_explicit && s.node_id == hub)
        .cloned()
        .collect();
    if seeds.is_empty() {
        return Err("routed-call requires an explicitly named Hub seed".into());
    }
    let pair = WirePair::from_file(target.into(), &key_file)?;
    // This one-shot client has no inbound actors or advertised listener.
    config.bind = None;
    config.direct_addr = None;
    let remote = RemoteActorSystem::new(config.with_seeds(Vec::new()), Arc::new(NoActors))?;
    let operation = async {
        remote.start().await?;
        let mut last = None;
        for seed in &seeds {
            match remote.connect(seed).await {
                Ok(()) => {
                    last = None;
                    break;
                }
                Err(error) => last = Some(error),
            }
        }
        if let Some(error) = last {
            return Err(error.into());
        }
        let actor = remote.routed_wire_ref(&address, pair)?;
        if tell {
            actor
                .deliver_encoded_with_ack(&kind, bytes.into(), timeout)
                .await?;
            Ok::<_, Error>(serde_json::json!({"completed": true}))
        } else {
            let (kind, payload) = actor.ask_encoded(&kind, bytes.into(), timeout).await?;
            Ok(
                serde_json::json!({"type_key": kind, "payload_hex": crate::debug::replay::hex_encode(&payload)}),
            )
        }
    };
    let run = tokio::time::timeout(timeout, operation).await;
    let shutdown = remote.shutdown().await;
    let reply = run??;
    shutdown?;
    writeln!(std::io::stdout().lock(), "{reply}")?;
    Ok(())
}
