// SPDX-License-Identifier: AGPL-3.0-only
//! Complete, connection-scoped prefix views exchanged by certified relay peers.
use super::RemoteActorSystem;
use crate::{
    error::RemoteError,
    frame::{Frame, BODY_FIXED_OVERHEAD},
    handshake::{caps, TopologyRole},
    topology::{route_digest, RouteEntry},
    transport::FrameSender,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Mutex,
};

pub(crate) const MAX_BYTES: usize = 64 * 1024;
/// Maximum number of route prefixes in a single local publication set or peer view.
pub const MAX_ROUTE_PREFIXES: usize = 256;
const LEGACY_ROUTE_PREFIXES: usize = 64;
const MAX_HOPS: usize = 8;

pub(crate) fn supported(role: TopologyRole, capabilities: u32, limit: u32) -> bool {
    matches!(role, TopologyRole::Hub | TopologyRole::Border)
        && capabilities & caps::MEMBERSHIP_GOSSIP != 0
        && limit as usize > MAX_BYTES + BODY_FIXED_OVERHEAD
}

#[derive(Default)]
pub(super) struct Publications {
    version: u64,
    prefixes: BTreeMap<String, u64>,
}

fn destination(prefix: &str) -> Option<&str> {
    let node = crate::ingress::target_node(prefix)?;
    let root = prefix.len() == "parrot://".len() + node.len() + 1;
    (prefix.len() <= 4096
        && parrot_config::endpoint::validate_node_id(node).is_ok()
        && (root || crate::actor_path::split(prefix).is_some()))
    .then_some(node)
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct Route {
    entry: RouteEntry,
    // Publisher first, immediate physical sender last.
    path: Vec<String>,
}

impl Route {
    fn matches(&self, path: &str) -> bool {
        let prefix = &self.entry.prefix;
        path.strip_prefix(prefix).is_some_and(|suffix| {
            suffix.is_empty() || prefix.ends_with('/') || suffix.starts_with('/')
        })
    }

    fn valid(&self, from: &str, local: &str) -> bool {
        let Some(target) = destination(&self.entry.prefix) else {
            return false;
        };
        self.entry.version > 0
            && self.entry.next_hop == from
            && self.path.last().is_some_and(|node| node == from)
            && self.path.len() <= MAX_HOPS
            && self.path.len() == self.entry.cost as usize
            && target != local
            && self.path.iter().enumerate().all(|(i, n)| {
                n != target
                    && n != local
                    && !self.path[..i].contains(n)
                    && parrot_config::endpoint::validate_node_id(n).is_ok()
            })
    }

    // Conservative upper bound on bincode string, integer and collection headers.
    fn wire_budget(&self) -> usize {
        64 + self.entry.prefix.len()
            + self.entry.next_hop.len()
            + self.path.iter().map(|n| 9 + n.len()).sum::<usize>()
    }
}

#[derive(Default, Serialize, Deserialize)]
struct View {
    sequence: u64,
    digest: u64,
    routes: Vec<Route>,
}

fn digest(routes: &[Route]) -> u64 {
    routes.iter().fold(0, |value, route| {
        value ^ route_digest(std::slice::from_ref(&route.entry))
    })
}

pub(crate) struct PeerRoutes {
    max_routes: usize,
    received: Mutex<View>,
    sent: Mutex<View>,
}

impl PeerRoutes {
    pub(crate) fn new(large: bool) -> Self {
        Self {
            max_routes: if large {
                MAX_ROUTE_PREFIXES
            } else {
                LEGACY_ROUTE_PREFIXES
            },
            received: Mutex::default(),
            sent: Mutex::default(),
        }
    }

    pub(super) fn receive(&self, body: &[u8], from: &str, local: &str) -> bool {
        use parrot_api::message::{serde_remote_deserialize_with_limits, RemoteDecodeLimits};
        let Ok(view) = serde_remote_deserialize_with_limits::<View>(
            body,
            RemoteDecodeLimits {
                max_payload_bytes: MAX_BYTES,
                max_values: 4096.max(16 + self.max_routes * (10 + MAX_HOPS)),
                max_depth: 12,
            },
        ) else {
            return false;
        };
        if view.sequence == 0
            || view.routes.len() > self.max_routes
            || !view
                .routes
                .windows(2)
                .all(|pair| pair[0].entry.prefix < pair[1].entry.prefix)
            || !view.routes.iter().all(|r| r.valid(from, local))
            || view.digest != digest(&view.routes)
        {
            return false;
        }
        let mut previous = self.received.lock().unwrap();
        if view.sequence > previous.sequence {
            *previous = view;
        } else if view.sequence == previous.sequence && view.routes != previous.routes {
            return false;
        }
        true
    }

    fn send(&self, routes: Vec<Route>, sender: &FrameSender, membership: &Frame) {
        let mut sent = self.sent.lock().unwrap();
        if routes == sent.routes {
            return;
        }
        let Some(sequence) = sent.sequence.checked_add(1) else {
            sender.close();
            return;
        };
        let next = View {
            sequence,
            digest: digest(&routes),
            routes,
        };
        let mut payload = vec![crate::admin::sys_event_tag::PREFIX_ROUTES];
        bincode::serde::encode_into_std_write(&next, &mut payload, bincode::config::standard())
            .expect("serializing owned prefix routes into a Vec");
        debug_assert!(payload.len() <= MAX_BYTES + 1);
        let mut frame = membership.clone();
        frame.payload = payload.into();
        if sender.send_frame_sync(frame).is_ok() {
            *sent = next;
        }
    }
}

impl RemoteActorSystem {
    /// Advertise a node root (parrot://worker/) or an actor subtree to mTLS
    /// Hub/Border neighbors. Publication follows the direct worker connection.
    pub fn publish_route_prefix(&self, prefix: &str) -> Result<(), RemoteError> {
        if self.is_closing() {
            return Err(RemoteError::ShuttingDown);
        }
        if !self.is_relay_endpoint()
            || self.config.security.credentials().is_none()
            || !self.config.membership_gossip_enabled()
        {
            return Err(RemoteError::Transport(
                "prefix publication requires an mTLS Hub or Border with membership gossip".into(),
            ));
        }
        if destination(prefix).is_none_or(|target| target == self.config.node_id) {
            return Err(RemoteError::Transport("invalid remote route prefix".into()));
        }
        let mut local = self.prefix_publications.lock().unwrap();
        if local.prefixes.contains_key(prefix) {
            return Ok(());
        }
        let total: usize = local.prefixes.keys().map(String::len).sum();
        if local.prefixes.len() >= MAX_ROUTE_PREFIXES
            || total
                + prefix.len()
                + (local.prefixes.len() + 1) * (73 + 2 * self.config.node_id.len())
                > MAX_BYTES - 64
        {
            return Err(RemoteError::Transport(
                "prefix publication capacity exhausted".into(),
            ));
        }
        let version = local
            .version
            .checked_add(1)
            .ok_or_else(|| RemoteError::Transport("prefix version exhausted".into()))?;
        local.version = version;
        local.prefixes.insert(prefix.to_owned(), version);
        Ok(())
    }

    /// Withdraw a local publication; repeat calls return false.
    pub fn withdraw_route_prefix(&self, prefix: &str) -> bool {
        self.prefix_publications
            .lock()
            .unwrap()
            .prefixes
            .remove(prefix)
            .is_some()
    }

    fn prefix_peers(&self) -> (HashSet<String>, Vec<FrameSender>) {
        let links = self.links.read().unwrap();
        let mut direct = HashSet::new();
        let mut peers = Vec::new();
        for link in links.iter().rev().filter(|l| !l.sender.is_closed()) {
            if direct.insert(link.node_id().to_owned()) && link.sender.prefix_routes.is_some() {
                peers.push(link.sender.clone());
            }
        }
        (direct, peers)
    }

    fn learned_route(&self, path: &str) -> Option<(RouteEntry, FrameSender)> {
        let mut best: Option<(RouteEntry, FrameSender)> = None;
        for peer in self.prefix_peers().1 {
            let routes = peer.prefix_routes.as_ref()?.received.lock().unwrap();
            for route in routes.routes.iter().filter(|r| r.matches(path)) {
                if best.as_ref().is_none_or(|(b, _)| {
                    route.entry.prefix.len() > b.prefix.len()
                        || (route.entry.prefix.len() == b.prefix.len()
                            && route.entry.preferred_to(b))
                }) {
                    best = Some((route.entry.clone(), peer.clone()));
                }
            }
        }
        best
    }

    /// Inspect the live learned prefix used when there is no direct connection.
    pub fn learned_prefix_route(&self, path: &str) -> Option<RouteEntry> {
        self.learned_route(path).map(|(entry, _)| entry)
    }

    pub(super) fn prefix_sender(&self, path: &str) -> Option<FrameSender> {
        self.learned_route(path).map(|(_, peer)| peer)
    }

    pub(super) fn gossip_prefix_routes(&self, cursor: &mut usize, membership: &Frame) {
        if !self.is_relay_endpoint() || self.config.swim.gossip_fanout == 0 {
            return;
        }
        let (direct, mut peers) = self.prefix_peers();
        peers.retain(|peer| self.config.security.control_policy().allows_cluster(peer));
        if peers.is_empty() {
            return;
        }
        // SWIM can know thousands of indirect members. A connection-scoped view
        // only goes to a certified adjacent relay, so rotate over those links.
        peers.sort_unstable_by(|a, b| a.node_id().cmp(b.node_id()));
        let fanout = peers.len().min(self.config.swim.gossip_fanout);
        let start = *cursor % peers.len();
        for i in 0..fanout {
            self.send_prefix_routes(
                &peers[(start + i) % peers.len()],
                membership,
                &direct,
                &peers,
            );
        }
        *cursor = (start + fanout) % peers.len();
    }

    fn send_prefix_routes(
        &self,
        sender: &FrameSender,
        membership: &Frame,
        direct: &HashSet<String>,
        peers: &[FrameSender],
    ) {
        let id = &self.config.node_id;
        let state = sender.prefix_routes.as_ref().unwrap();
        let mut routes = Vec::new();
        let mut budget = MAX_BYTES - 64;
        // Reserve space for our attached workers before offering transit paths.
        // A full mesh must still advertise every local worker to each neighbor.
        for (prefix, version) in &self.prefix_publications.lock().unwrap().prefixes {
            if routes.len() == state.max_routes {
                break;
            }
            if destination(prefix).is_some_and(|n| direct.contains(n) && n != sender.node_id()) {
                let route = Route {
                    entry: RouteEntry {
                        prefix: prefix.clone(),
                        next_hop: id.clone(),
                        version: *version,
                        cost: 1,
                    },
                    path: vec![id.clone()],
                };
                // Admission reserves this exact cost for all local publications.
                budget -= route.wire_budget();
                routes.push(route);
            }
        }
        let slots = state.max_routes - routes.len();
        if slots > 0 {
            let mut best = BTreeMap::<String, Route>::new();
            for peer in peers
                .iter()
                .filter(|peer| peer.node_id() != sender.node_id())
            {
                let learned = peer
                    .prefix_routes
                    .as_ref()
                    .unwrap()
                    .received
                    .lock()
                    .unwrap();
                for route in &learned.routes {
                    let prefix = &route.entry.prefix;
                    if route.path.len() >= MAX_HOPS
                        || route.path.iter().any(|hop| hop == sender.node_id())
                        || destination(prefix).is_some_and(|target| direct.contains(target))
                        || best
                            .get(prefix)
                            .is_some_and(|current| !route.entry.preferred_to(&current.entry))
                    {
                        continue;
                    }
                    if best.len() == slots
                        && best.last_key_value().is_some_and(|(last, _)| prefix > last)
                    {
                        continue;
                    }
                    best.insert(prefix.clone(), route.clone());
                    if best.len() > slots {
                        best.pop_last();
                    }
                }
            }
            for mut route in best.into_values() {
                route.path.push(id.clone());
                route.entry.next_hop.clone_from(id);
                route.entry.cost += 1;
                if let Some(remaining) = budget.checked_sub(route.wire_budget()) {
                    budget = remaining;
                    routes.push(route);
                }
            }
            routes.sort_unstable_by(|a, b| a.entry.prefix.cmp(&b.entry.prefix));
        }
        state.send(routes, sender, membership);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route() -> Route {
        Route {
            entry: RouteEntry {
                prefix: "parrot://worker/echo".into(),
                next_hop: "border".into(),
                cost: 1,
                version: 1,
            },
            path: vec!["border".into()],
        }
    }

    #[test]
    fn full_writer_retries_withdrawal_and_late_snapshot_cannot_resurrect_it() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let sender = FrameSender::new(tx, "consumer");
        let outgoing = PeerRoutes::new(false);
        let incoming = PeerRoutes::new(false);
        let template =
            crate::admin::reply_frame(0, "", &crate::admin::AdminReply::Stopped { req_id: 0 });
        outgoing.send(vec![route()], &sender, &template);
        // Leave the publication in the only queue slot during withdrawal.
        outgoing.send(Vec::new(), &sender, &template);
        let first = rx.try_recv().unwrap().payload;
        assert!(incoming.receive(&first[1..], "border", "consumer"));
        assert_eq!(incoming.received.lock().unwrap().routes, [route()]);
        outgoing.send(Vec::new(), &sender, &template);
        let withdrawn = rx.try_recv().unwrap().payload;
        assert!(incoming.receive(&withdrawn[1..], "border", "consumer"));
        assert!(incoming.receive(&first[1..], "border", "consumer"));
        assert!(incoming.received.lock().unwrap().routes.is_empty());
        outgoing.send(Vec::new(), &sender, &template);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn negotiated_capacity_accepts_only_complete_bounded_views() {
        let legacy = PeerRoutes::new(false);
        let expanded = PeerRoutes::new(true);
        for count in [64, 65, 256, 257] {
            let routes = (0..count)
                .map(|i| {
                    let mut r = route();
                    r.entry.prefix = format!("parrot://worker{i:03}/");
                    r.path = (1..MAX_HOPS).map(|n| format!("hub{n}")).collect();
                    r.path.push("border".into());
                    r.entry.cost = MAX_HOPS as u32;
                    r
                })
                .collect::<Vec<_>>();
            let view = View {
                sequence: count as u64,
                digest: digest(&routes),
                routes,
            };
            let bytes = bincode::serde::encode_to_vec(view, bincode::config::standard()).unwrap();
            assert!(bytes.len() <= MAX_BYTES);
            assert_eq!(legacy.receive(&bytes, "border", "consumer"), count <= 64);
            assert_eq!(expanded.receive(&bytes, "border", "consumer"), count <= 256);
        }
        assert_eq!(legacy.received.lock().unwrap().routes.len(), 64);
        assert_eq!(expanded.received.lock().unwrap().routes.len(), 256);
    }

    #[test]
    fn route_paths_bind_the_peer_exclude_loops_and_match_subtree_boundaries() {
        let mut r = route();
        assert!(r.matches("parrot://worker/echo/child"));
        assert!(!r.matches("parrot://worker/echo2"));
        assert!(r.valid("border", "consumer"));
        assert!(!r.valid("other", "consumer"));
        for prior in ["consumer", "border", "worker"] {
            r.path = vec![prior.into(), "border".into()];
            r.entry.cost = 2;
            assert!(!r.valid("border", "consumer"));
        }
    }
}
