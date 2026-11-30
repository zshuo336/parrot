// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use futures::{stream, StreamExt};
use parrot_remote::swim::ProbeOutcome;

const INTERVAL: Duration = Duration::from_millis(250);
const DIAL_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_PARALLEL: usize = 8;

async fn observe(remote: &Arc<RemoteActorSystem>, addr: &NodeAddr, suspect: bool) -> ProbeOutcome {
    if addr.node_id == remote.config.node_id {
        return ProbeOutcome::Reachable;
    }
    if remote
        .missing_direct_connections(&[&addr.node_id])
        .is_empty()
    {
        // A transport without negotiated membership probes can still report a
        // closed connection. Resource exhaustion in the prober is inconclusive.
        let result = remote.probe_member(&addr.node_id).await;
        if result != ProbeOutcome::Unavailable || !suspect {
            return result;
        }
        // A restarted peer may initiate the new link itself. When probes are
        // unavailable, require a fresh handshake to clear our previous failure.
        return match tokio::time::timeout(DIAL_TIMEOUT, remote.connect(addr)).await {
            Ok(Ok(())) => ProbeOutcome::Reachable,
            _ => ProbeOutcome::Unavailable,
        };
    }
    match tokio::time::timeout(DIAL_TIMEOUT, remote.connect(addr)).await {
        Ok(Ok(())) => ProbeOutcome::Reachable,
        _ if remote
            .missing_direct_connections(&[&addr.node_id])
            .is_empty() =>
        {
            ProbeOutcome::Reachable
        }
        _ => ProbeOutcome::Failed,
    }
}

pub(super) async fn monitor(shared: Arc<Shared>) {
    let mut observed = None;
    let mut failures = BTreeMap::<String, u8>::new();
    let mut retry_drain = false;
    loop {
        tokio::time::sleep(INTERVAL).await;
        let (routes, configured, active) = {
            let placement = shared.placement.read().unwrap_or_else(|e| e.into_inner());
            (
                placement.routes.clone(),
                placement.configured.clone(),
                placement.ring.nodes(),
            )
        };
        if !observed
            .as_ref()
            .is_some_and(|old| Arc::ptr_eq(old, &routes))
        {
            failures.clear();
            retry_drain = false;
            observed = Some(routes.clone());
        }
        let endpoints = routes
            .values()
            .map(|addr| (addr.clone(), failures.contains_key(&addr.node_id)))
            .collect::<Vec<_>>();
        let mut probes = stream::iter(endpoints)
            .map(|(addr, suspect)| {
                let remote = &shared.remote;
                async move { (observe(remote, &addr, suspect).await, addr.node_id) }
            })
            .buffer_unordered(MAX_PARALLEL);
        while let Some((result, node)) = probes.next().await {
            match result {
                ProbeOutcome::Reachable => {
                    failures.remove(&node);
                }
                ProbeOutcome::Failed => {
                    let count = failures.entry(node).or_default();
                    *count = count.saturating_add(1);
                }
                ProbeOutcome::Unavailable => {}
            }
        }
        let available: Vec<_> = routes
            .keys()
            .filter(|node| failures.get(*node).copied().unwrap_or(0) < 2)
            .cloned()
            .collect();
        if available == active && !retry_drain {
            continue;
        }
        let Ok(ring) = HashRing::try_new(&available, 256) else {
            continue;
        };
        let placement = Placement {
            routes,
            configured,
            ring: Arc::new(ring),
        };
        let result = shared
            .control(|reply| Command::Refresh(placement, reply), false)
            .await;
        retry_drain = result.is_err();
        if let Err(e) = result {
            tracing::warn!(family = %shared.name, error = %e, "shard placement drain requires retry");
        }
    }
}
