//! Standard single-node process. See parrot_node for the configuration contract.
mod credential_feed;
use parrot_node::{
    configuration::NodeSettings,
    runtime::{self, NodeError, RunningNode, ShutdownSignal},
};

fn main() -> std::process::ExitCode {
    match start() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("[parrot-node] {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn start() -> Result<(), NodeError> {
    let workers = match std::env::var_os("PARROT_NODE_WORKER_THREADS") {
        None => 4,
        Some(value) => value
            .to_str()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| (1..=parrot_config::ThreadResolved::MAX_WORKERS).contains(n))
            .ok_or_else(|| {
                format!(
                    "PARROT_NODE_WORKER_THREADS must be in 1..={}",
                    parrot_config::ThreadResolved::MAX_WORKERS
                )
            })?,
    };
    let healthcheck = std::env::var("PARROT_HEALTHCHECK").as_deref() == Ok("1");
    let mut builder = if healthcheck {
        // A one-shot handshake can drive I/O on the calling thread.
        tokio::runtime::Builder::new_current_thread()
    } else {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.worker_threads(workers);
        builder
    };
    builder.enable_all().build()?.block_on(run(healthcheck))
}

async fn run(healthcheck: bool) -> Result<(), NodeError> {
    let mut prefixes = Vec::new();
    let mut args = std::env::args_os().skip(1);
    while let Some(flag) = args.next() {
        if flag != "--publish-prefix" {
            return Err(format!("unknown node argument: {flag:?}").into());
        }
        let prefix = args
            .next()
            .and_then(|arg| arg.into_string().ok())
            .filter(|arg| !arg.is_empty() && !arg.starts_with("--"))
            .ok_or("--publish-prefix requires an actor URI prefix")?;
        prefixes.push(prefix);
    }
    let native_service_policy_path = parrot_node::configuration::native_service_policy_request(
        std::env::var_os("PARROT_NATIVE_SERVICE_POLICY"),
    )?;
    let native_policy_path = parrot_node::configuration::native_messaging_policy_request(
        std::env::var_os("PARROT_NATIVE_MESSAGING_POLICY"),
    )?;
    let policy_path = parrot_node::configuration::wasm_messaging_policy_request(std::env::var_os(
        "PARROT_WASM_MESSAGING_POLICY",
    ))?;
    let native_digests = parrot_node::configuration::native_digest_requests(std::env::var_os(
        "PARROT_TRUST_NATIVE_SHA256",
    ))?;
    let service_policy_path = parrot_node::configuration::wasm_service_policy_request(
        std::env::var_os("PARROT_WASM_SERVICE_POLICY"),
    )?;
    let settings = NodeSettings::load()?;
    #[cfg(feature = "dylib")]
    let native_messaging = match native_policy_path {
        Some(path) => parrot_app::host::dylib::NativeMessagingPolicy::load_file(path).await?,
        None => Default::default(),
    };
    #[cfg(feature = "dylib")]
    let native_services = match native_service_policy_path {
        Some(path) => parrot_app::host::dylib::NativeServicePolicy::load_file(path).await?,
        None => Default::default(),
    };
    #[cfg(not(feature = "dylib"))]
    debug_assert!(native_service_policy_path.is_none());
    #[cfg(not(feature = "dylib"))]
    debug_assert!(native_policy_path.is_none());
    #[cfg(feature = "wasm")]
    let wasm_messaging = match policy_path {
        Some(path) => parrot_app::host::wasm::WasmMessagingPolicy::load_file(path).await?,
        None => Default::default(),
    };
    #[cfg(not(feature = "wasm"))]
    debug_assert!(policy_path.is_none());
    #[cfg(feature = "wasm")]
    let wasm_services = match service_policy_path {
        Some(path) => parrot_app::host::wasm::WasmServicePolicy::load_file(path).await?,
        None => Default::default(),
    };
    #[cfg(not(feature = "wasm"))]
    debug_assert!(service_policy_path.is_none());
    let mut feed = credential_feed::Feed::load(&settings, healthcheck)?;
    let initial = match &feed {
        Some(feed) => Some(feed.fetch().await?.ok_or("missing initial credentials")?),
        None => None,
    };
    let credentials = initial.as_ref().map(|update| &update.credentials);
    if healthcheck {
        return runtime::healthcheck_with_credentials(&settings, credentials).await;
    }
    if let (Some(feed), Some(update)) = (&mut feed, &initial) {
        feed.record(update)?;
    }
    let mut signal = ShutdownSignal::install()?;
    #[cfg(unix)]
    let mut reload = match settings.resolved.remote.security {
        parrot_config::RemoteSecurityResolved::MutualTls { .. } => Some(
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?,
        ),
        _ => None,
    };
    let options = parrot_node::HostOptions {
        #[cfg(feature = "dylib")]
        native_messaging,
        #[cfg(feature = "dylib")]
        native_services,
        #[cfg(feature = "wasm")]
        wasm_messaging,
        #[cfg(feature = "wasm")]
        wasm_services,
        #[cfg(feature = "dylib")]
        native: {
            // SAFETY: this executable treats the explicit operator environment list
            // as acceptance of the full documented native ABI/dependency contract.
            // Safe library startup and remote commands never create this authority.
            unsafe { parrot_node::NativeTrust::authorize(&native_digests) }?
        },
    };
    #[cfg(not(feature = "dylib"))]
    debug_assert!(native_digests.is_empty());
    let mut inboxes = Vec::new();
    if let Some(directory) = std::env::var_os("PARROT_DURABLE_COUNTER_DIR") {
        if directory.is_empty() {
            return Err("PARROT_DURABLE_COUNTER_DIR must name a storage directory".into());
        }
        let id = settings
            .resolved
            .remote
            .node
            .node_id
            .as_deref()
            .ok_or("durable counter requires node identity")?;
        inboxes
            .push(parrot_node::inboxes::open_counter(std::path::Path::new(&directory), id).await?);
    }
    let node = RunningNode::start_with_inboxes(&settings, &options, credentials, inboxes).await?;
    if let (Some(feed), Some(update)) = (&mut feed, initial) {
        feed.accept(&update);
    }
    let result = async {
        for prefix in &prefixes {
            node.remote.publish_route_prefix(prefix)?;
        }
        let endpoint = node.endpoint()?;
        if let Some(path) = &settings.ready_file {
            publish_readiness(path, &endpoint)?;
        }
        use std::io::Write;
        writeln!(std::io::stdout(), "PARROT_NODE_READY={endpoint}")?;
        std::io::stdout().flush()?;
        let maintain_credentials = async {
            loop {
                let reload_requested = async {
                    #[cfg(unix)]
                    if let Some(signal) = &mut reload {
                        if signal.recv().await.is_some() {
                            return;
                        }
                    }
                    std::future::pending::<()>().await
                };
                if let Some(feed) = &mut feed {
                    tokio::select! {
                        _ = tokio::time::sleep(feed.interval) => (),
                        _ = reload_requested => (),
                    }
                    let result: Result<(), NodeError> = async {
                        if let Some(update) = feed.fetch().await? {
                            feed.record(&update)?;
                            node.remote.reload_mtls(&update.credentials).await?;
                            feed.accept(&update);
                        }
                        Ok(())
                    }
                    .await;
                    if let Err(error) = result {
                        eprintln!("[parrot-node] credential feed update rejected: {error}");
                    }
                } else {
                    reload_requested.await;
                    match node.reload_mtls(&settings).await {
                        Ok(()) => eprintln!("[parrot-node] mTLS credentials reloaded"),
                        Err(error) => eprintln!("[parrot-node] mTLS reload rejected: {error}"),
                    }
                }
            }
        };
        tokio::select! {
            biased;
            _ = signal.wait() => Ok::<(), NodeError>(()),
            error = node.wait_directory_failure() => Err(error),
            _ = maintain_credentials => unreachable!(),
        }
    }
    .await;
    let cleanup = node.shutdown().await;
    result?;
    cleanup
}

// A polling orchestrator must see either the previous endpoint or the complete
// new endpoint. The file is an address record, not a liveness signal.
fn publish_readiness(path: &std::path::Path, endpoint: &str) -> Result<(), NodeError> {
    use std::io::Write;
    let name = path
        .file_name()
        .ok_or("readiness path requires a filename")?;
    let mut temporary_name = name.to_os_string();
    temporary_name.push(format!(".{}.tmp", std::process::id()));
    let temporary = path.with_file_name(temporary_name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let result = (|| -> std::io::Result<()> {
        file.write_all(endpoint.as_bytes())?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(Into::into)
}
