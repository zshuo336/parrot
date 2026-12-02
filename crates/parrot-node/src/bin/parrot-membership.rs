// SPDX-License-Identifier: AGPL-3.0-only
use parrot_api::types::BoxedActorRef;
use parrot_remote::{
    roles::directory::{
        client::DirectoryClient,
        membership::{MembershipOperation, MembershipVersion},
    },
    LocalLookup, RemoteActorSystem, RemoteConfig, RemoteSecurity,
};
use std::{sync::Arc, time::Duration};

struct Empty;
#[async_trait::async_trait]
impl LocalLookup for Empty {
    async fn lookup(&self, _: &str) -> Option<BoxedActorRef> {
        None
    }
}
type Error = Box<dyn std::error::Error + Send + Sync>;
const USAGE: &str = "usage: parrot-membership migrate CONFIG\n       parrot-membership CONFIG GROUP PEER observe | begin TERM INDEX VOTER... | finish TERM INDEX";

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<(), Error> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let [mode, path] = args.as_slice() {
        if mode == "migrate" {
            let cfg = parrot_config::ParrotConfig::builder()
                .load_file(path)?
                .build()?
                .remote;
            let directory = cfg
                .directory
                .ok_or("expected a Directory host configuration")?;
            let voters = directory
                .initial_voters
                .ok_or("initial_voters must list the complete old fixed group")?;
            let id = cfg
                .node
                .node_id
                .ok_or("expected an explicit local node_id")?;
            let mut roster = vec![id.clone()];
            for route in directory.peers {
                roster.push(
                    parrot_config::endpoint::SeedEndpoint::parse(&route, &cfg.node.scheme)?.node_id,
                );
            }
            let converted = parrot_remote::roles::directory::DurableDirectory::migrate_fixed(
                std::path::Path::new(&directory.storage_dir),
                &directory.group,
                id,
                voters,
                roster,
            )?;
            println!("{}", serde_json::json!({"converted":converted}));
            return Ok(());
        }
    }
    let (config, fields) = args.split_first().ok_or(USAGE)?;
    let fields = fields
        .iter()
        .map(|s| {
            s.to_str()
                .ok_or("membership arguments after CONFIG must be UTF-8")
        })
        .collect::<Result<Vec<_>, _>>()?;
    let [group, target, action, rest @ ..] = fields.as_slice() else {
        return Err(USAGE.into());
    };
    let operation = match (*action, rest) {
        ("observe", []) => MembershipOperation::Observe,
        ("begin" | "finish", [term, index, voters @ ..]) => {
            let expected = MembershipVersion {
                term: term.parse()?,
                index: index.parse()?,
            };
            match (*action, voters.is_empty()) {
                ("begin", false) => MembershipOperation::Begin {
                    expected,
                    voters: voters.iter().map(|s| (*s).to_owned()).collect(),
                },
                ("finish", true) => MembershipOperation::Finish { expected },
                _ => return Err(USAGE.into()),
            }
        }
        _ => return Err(USAGE.into()),
    };
    let mut resolved = parrot_config::ParrotConfig::builder()
        .load_file(config)?
        .build()?;
    resolved.remote.node.seeds = vec![(*target).to_owned()];
    let mut cfg = RemoteConfig::from_resolved_async(&resolved, Duration::from_secs(5)).await?;
    if !matches!(cfg.security, RemoteSecurity::MutualTls { .. }) {
        return Err("membership client configuration requires mTLS".into());
    }
    let candidates = std::mem::take(&mut cfg.seeds);
    if candidates.is_empty() || candidates.iter().any(|route| !route.identity_is_explicit) {
        return Err("expected a route with an explicit peer identity".into());
    }
    cfg.bind = None;
    let remote = RemoteActorSystem::new(cfg, Arc::new(Empty))?;
    remote.start().await?;
    let result = async {
        let client = DirectoryClient::new(remote.clone(), *group)?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut last_error = None;
        for (i, peer) in candidates.iter().enumerate() {
            let budget = deadline.saturating_duration_since(tokio::time::Instant::now())
                / (candidates.len() - i) as u32;
            match tokio::time::timeout(budget, remote.connect(peer)).await {
                Ok(Ok(())) => {
                    return Ok::<_, Error>(
                        client
                            .membership(peer, operation, Duration::from_secs(10))
                            .await?,
                    )
                }
                Ok(Err(e)) => last_error = Some(e.to_string()),
                Err(_) => last_error = Some("connection deadline elapsed".into()),
            }
        }
        Err(last_error.unwrap_or_default().into())
    }
    .await;
    remote.shutdown().await?;
    println!("{}", serde_json::to_string(&result?)?);
    Ok(())
}
