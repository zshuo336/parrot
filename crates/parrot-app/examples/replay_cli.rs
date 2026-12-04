//! An application binary with its own Props factory and codec, using the real
//! shared CLI. First `capture new.jsonl`, then `replay --manifest ... --input
//! new.jsonl --report new-report.json --target-node capture-server`.
#[path = "support/replay_counter.rs"]
mod counter;
#[tokio::main]
async fn main() -> std::process::ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let result = if args.first().and_then(|a| a.to_str()) == Some("capture") {
        if args.len() != 2 {
            Err("capture requires one new file path".into())
        } else {
            counter::capture(std::path::PathBuf::from(&args[1])).await
        }
    } else if args.first().and_then(|a| a.to_str()) == Some("capture-routed") {
        match &args[1..] {
            [path, pki, key] => capture_routed(path.as_ref(), pki.as_ref(), key.as_ref()).await,
            _ => Err("capture-routed requires a new capture path, a TLS directory and a binary Wire key file".into()),
        }
    } else {
        parrot_app::cli::execute(args).await
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("[replay-example] {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Capture the Hub's two network connections. Only the source and target receive
/// the actor key. TLS material is provisioned separately for each node.
async fn capture_routed(
    path: &std::path::Path,
    pki: &std::path::Path,
    key: &std::path::Path,
) -> Result<(), parrot_app::cli::Error> {
    use counter::{spawn, Count, Lookup};
    use parrot::thread::system::ThreadActorSystem;
    use parrot_api::types::BoxedActorRef;
    use parrot_remote::{
        routed_wire::RoutedWireEndpoint, tls::TlsConfig, topology::TopologyMode,
        wire_protection::WirePair, NodeAddr, RemoteActorSystem, RemoteConfig, TopologyRole,
    };
    use std::{sync::Arc, time::Duration};
    const SOURCE: &str = "source.test";
    const HUB: &str = "hub.test";
    const TARGET: &str = "target.test";
    const ADDRESS: &str = "parrot://target.test/user/counter";
    struct Empty;
    #[async_trait::async_trait]
    impl parrot_remote::LocalLookup for Empty {
        async fn lookup(&self, _: &str) -> Option<BoxedActorRef> {
            None
        }
    }
    let config = |id: &str| -> Result<RemoteConfig, parrot_app::cli::Error> {
        let dir = pki.join(id);
        let tls = TlsConfig::from_file_paths(
            &dir.join("cert.pem"),
            &dir.join("key.pem"),
            &pki.join("ca.pem"),
        )?;
        Ok(RemoteConfig::tcp(id, Some("127.0.0.1:0".parse()?)).with_mtls(tls, []))
    };
    let recording =
        parrot_app::debug::Recording::start(path, Default::default(), Default::default())?;
    let engine = ThreadActorSystem::shared(Default::default());
    let actor = spawn(engine.clone(), "/user/counter".into(), None).await?;
    let endpoint = RoutedWireEndpoint::new(
        ADDRESS,
        Arc::from(actor),
        WirePair::from_file(SOURCE.into(), key)?,
    )?;
    let target = RemoteActorSystem::new(config(TARGET)?, Arc::new(Lookup(Box::new(endpoint))))?;
    let hub = RemoteActorSystem::new(
        config(HUB)?
            .with_role(TopologyRole::Hub)
            .with_capture(recording.capture()),
        Arc::new(Empty),
    )?;
    let mut cfg = config(SOURCE)?;
    cfg.topology.mode = TopologyMode::Hub;
    let source = RemoteActorSystem::new(cfg, Arc::new(Empty))?;
    hub.start().await?;
    target.start().await?;
    source.start().await?;
    let hub_addr = NodeAddr::tcp(HUB, hub.local_addr().ok_or("missing Hub listener")?);
    target.connect(&hub_addr).await?;
    source.connect(&hub_addr).await?;
    let timeout = Duration::from_secs(5);
    tokio::time::timeout(timeout, async {
        loop {
            let links = hub.links_snapshot().await;
            if [SOURCE, TARGET].iter().all(|node| {
                links
                    .iter()
                    .any(|(id, peer, _)| id == node && !peer.is_closed())
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let route = source.routed_wire_ref(ADDRESS, WirePair::from_file(TARGET.into(), key)?)?;
    route.deliver_with_ack(Box::new(Count(2)), timeout).await?;
    let reply = route.ask(Box::new(Count(3)), timeout).await?;
    if reply.downcast_ref::<Count>().map(|n| n.0) != Some(5) {
        return Err("online counter expected 5".into());
    }
    source.shutdown().await?;
    target.shutdown().await?;
    hub.shutdown().await?;
    engine.shutdown_internal().await?;
    tokio::task::spawn_blocking(move || recording.finish()).await??;
    Ok(())
}
