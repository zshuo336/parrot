// SPDX-License-Identifier: AGPL-3.0-only
use parrot_node::{
    runtime::{NodeError, ShutdownSignal},
    sharding::ShardRouter,
};
use parrot_remote::NodeAddr;
use serde::Deserialize;
use std::{collections::HashSet, io::Read, os::unix::fs::OpenOptionsExt, path::Path};
use tokio::signal::unix::{signal, Signal, SignalKind};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    members: Vec<String>,
}

pub(super) struct Reload<'a> {
    path: &'a Path,
    inventory: &'a [NodeAddr],
    signal: Signal,
}
impl<'a> Reload<'a> {
    pub(super) fn new(path: &'a Path, inventory: &'a [NodeAddr]) -> Result<Self, NodeError> {
        let mut ids = HashSet::new();
        if inventory.len() > 64
            || inventory
                .iter()
                .any(|m| !m.identity_is_explicit || !ids.insert(&m.node_id))
        {
            return Err("expected at most 64 unique explicit shard member identities".into());
        }
        Ok(Self {
            path,
            inventory,
            signal: signal(SignalKind::hangup())?,
        })
    }

    pub(super) fn members(&self) -> Result<Vec<NodeAddr>, NodeError> {
        let file = std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(self.path)?;
        if !file.metadata()?.is_file() {
            return Err("expected a regular shard placement file".into());
        }
        let mut text = String::new();
        file.take(65537).read_to_string(&mut text)?;
        if text.len() > 65536 {
            return Err("shard placement exceeds 64 KiB".into());
        }
        let selection: Selection = toml::from_str(&text)?;
        let mut seen = HashSet::new();
        let mut members = Vec::new();
        for id in &selection.members {
            if !seen.insert(id) {
                return Err(format!("duplicate shard member {id}").into());
            }
            members.push(
                self.inventory
                    .iter()
                    .find(|n| &n.node_id == id)
                    .ok_or_else(|| format!("unknown shard member {id}"))?
                    .clone(),
            );
        }
        Ok(members)
    }

    pub(super) async fn run(
        mut self,
        router: &ShardRouter,
        stop: &mut ShutdownSignal,
    ) -> Result<(), NodeError> {
        loop {
            tokio::select! {
                () = stop.wait() => return Ok(()),
                event = self.signal.recv() => {
                    event.ok_or("shard placement signal stream closed")?;
                    let selected = match self.members() {
                        Ok(selected) => selected,
                        Err(error) => { eprintln!("invalid shard placement: {error}"); continue; }
                    };
                    match router.update_members(selected).await {
                        Ok(()) => println!("SHARDED_REGISTER_PLACEMENT_APPLIED"),
                        Err(error) => eprintln!("shard placement update incomplete: {error}"),
                    }
                }
            }
        }
    }
}
