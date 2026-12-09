//! Actual membership probes over authorized, established physical links.
use super::RemoteActorSystem;
use crate::{
    handshake::caps,
    swim::{ProbeEvent, ProbeOutcome, ProbeReply, ProbeRequest},
    transport::FrameSender,
};
use futures::{stream::FuturesUnordered, StreamExt};
use std::{collections::HashSet, sync::Weak, time::Duration};
use tokio::time::Instant;

fn eligible(system: &RemoteActorSystem, sender: &FrameSender) -> bool {
    !sender.is_closed()
        && sender.peer_capabilities() & caps::MEMBERSHIP_PROBES != 0
        && system
            .config
            .security
            .control_policy()
            .allows_cluster(sender)
}

pub(super) fn sole_uplink(system: &RemoteActorSystem) -> Option<FrameSender> {
    use crate::handshake::TopologyRole;
    if system.config.topology_role != TopologyRole::Normal
        || system.config.swim.indirect_probes == 0
    {
        return None;
    }
    let links = system.links.read().unwrap();
    let mut available = links.iter().filter(|link| eligible(system, &link.sender));
    let first = available.next()?;
    if matches!(first.role, TopologyRole::Hub | TopologyRole::Border) && available.next().is_none()
    {
        return Some(first.sender.clone());
    }
    None
}

fn is_helper(system: &RemoteActorSystem, target: &str, link: &super::Link) -> bool {
    link.node_id() != target
        && link.node_id() != system.config.node_id
        && eligible(system, &link.sender)
}

fn select_helpers(system: &RemoteActorSystem, target: &str) -> Vec<FrameSender> {
    let limit = system.config.swim.indirect_probes;
    if limit == 0 {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let links = system.links.read().unwrap();
    let mut candidates: Vec<_> = links
        .iter()
        .rev()
        .filter(|link| is_helper(system, target, link) && seen.insert(link.node_id()))
        .collect();
    candidates.sort_unstable_by(|a, b| a.node_id().cmp(b.node_id()));
    if candidates.len() > limit {
        let cursor = system
            .probe_cursor
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let offset = cursor % candidates.len();
        candidates.rotate_left(offset);
    }
    candidates
        .into_iter()
        .take(limit)
        .map(|link| link.sender.clone())
        .collect()
}

pub(super) async fn observe(weak: Weak<RemoteActorSystem>, target: String) -> ProbeOutcome {
    let (state, direct, direct_budget, total, shutdown) = {
        let Some(system) = weak.upgrade() else {
            return ProbeOutcome::Unavailable;
        };
        if system.is_closing() || !system.config.membership_gossip_enabled() {
            return ProbeOutcome::Unavailable;
        }
        let total = system.config.swim.probe_timeout;
        let direct = system.direct_sender_of(&target);
        let direct_budget = direct
            .as_ref()
            .filter(|sender| eligible(&system, sender))
            .map(|_| {
                if system.config.swim.indirect_probes > 0
                    && system
                        .links
                        .read()
                        .unwrap()
                        .iter()
                        .any(|link| is_helper(&system, &target, link))
                {
                    total / 2
                } else {
                    total
                }
            });
        (
            system.probes.clone(),
            direct,
            direct_budget,
            total,
            system.shutdown_tx.subscribe(),
        )
    };
    let deadline = Instant::now() + total;
    let mut failed = false;
    // The target can acquire a new direct route during either probe leg,
    // even if it had no direct connection when the observation began.
    let route_replaced = || {
        weak.upgrade()
            .and_then(|system| system.direct_sender_of(&target))
            .is_some_and(|current| {
                direct
                    .as_ref()
                    .is_none_or(|old| !current.same_connection(old))
            })
    };
    if let (Some(sender), Some(budget)) = (&direct, direct_budget) {
        let result = state
            .clone()
            .exchange(
                sender.clone(),
                target.clone(),
                false,
                budget,
                shutdown.clone(),
            )
            .await;
        if result == ProbeOutcome::Reachable {
            return result;
        }
        failed = result == ProbeOutcome::Failed && !route_replaced();
    }
    let mut requests = FuturesUnordered::new();
    let Some(system) = weak.upgrade() else {
        return ProbeOutcome::Unavailable;
    };
    let helpers = select_helpers(&system, &target);
    drop(system);
    for sender in helpers {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        requests.push(state.clone().exchange(
            sender,
            target.clone(),
            true,
            remaining,
            shutdown.clone(),
        ));
    }
    while let Some(result) = requests.next().await {
        match result {
            ProbeOutcome::Reachable => return result,
            ProbeOutcome::Failed => failed = true,
            ProbeOutcome::Unavailable => {}
        }
    }
    if failed && !route_replaced() {
        ProbeOutcome::Failed
    } else {
        ProbeOutcome::Unavailable
    }
}

fn reply(back: &FrameSender, request: ProbeRequest, outcome: ProbeOutcome, indirect: bool) {
    let body = ProbeReply {
        request_id: request.request_id,
        target: request.target,
        outcome,
    };
    let event = if indirect {
        ProbeEvent::PingReqAck(body)
    } else {
        ProbeEvent::Pong(body)
    };
    if let Ok(frame) = event.frame() {
        let _ = back.send_frame_sync(frame);
    }
}

/// Never await helper work in the inbound dispatch loop. Acquire a bounded slot
/// before spawning an owned task; its lifetime is also scoped to the requester.
pub(super) fn handle(weak: Weak<RemoteActorSystem>, event: ProbeEvent, back: &FrameSender) {
    let Some(system) = weak.upgrade() else {
        return;
    };
    if !system.config.membership_gossip_enabled() {
        return;
    }
    match event {
        ProbeEvent::Pong(body) => {
            system.probes.complete(body, false, back);
        }
        ProbeEvent::PingReqAck(body) => {
            system.probes.complete(body, true, back);
        }
        ProbeEvent::Ping(request) => {
            let outcome = if request.target == system.config.node_id {
                ProbeOutcome::Reachable
            } else {
                ProbeOutcome::Unavailable
            };
            reply(back, request, outcome, false);
        }
        ProbeEvent::PingReq(request) => {
            let target = system
                .direct_sender_of(&request.target)
                .filter(|sender| eligible(&system, sender) && !sender.same_connection(back));
            let permit = system.probes.helper();
            let (Some(target), Some(permit)) = (target, permit) else {
                reply(back, request, ProbeOutcome::Unavailable, true);
                return;
            };
            let state = system.probes.clone();
            let shutdown = system.shutdown_tx.subscribe();
            let back = back.clone();
            let deadline = Instant::now() + Duration::from_millis(u64::from(request.budget_ms));
            system.spawn_background(async move {
                let _permit = permit;
                tokio::select! {
                    biased;
                    _ = back.closed() => {},
                    _ = async {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        let mut outcome = state.exchange(target.clone(), request.target.clone(), false, remaining, shutdown).await;
                        if outcome == ProbeOutcome::Failed {
                            let replaced = weak.upgrade().and_then(|system| system.direct_sender_of(&request.target))
                                .is_some_and(|current| !current.same_connection(&target));
                            if replaced { outcome = ProbeOutcome::Unavailable; }
                        }
                        reply(&back, request, outcome, true);
                    } => {},
                }
            });
        }
    }
}
