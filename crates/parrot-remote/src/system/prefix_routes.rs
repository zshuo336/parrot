// SPDX-License-Identifier: AGPL-3.0-only
//! Complete, connection-scoped prefix views exchanged by certified relay peers.
use super::RemoteActorSystem;
use crate::{
    error::RemoteError,
    frame::{Frame, BODY_FIXED_OVERHEAD},
    handshake::{caps, TopologyRole},
    topology::{digest_entries, RouteEntry},
    transport::FrameSender,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, Mutex},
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

impl View {
    fn routes_for_node<'a>(&'a self, root: &'a str) -> impl Iterator<Item = &'a Route> {
        // Receive accepts only strictly ordered prefixes. Every route for one
        // destination starts with the same slash-terminated node root. Views
        // whose bounds exclude the root need no binary search.
        let mut routes = self.routes.as_slice();
        if let (Some(first), Some(last)) = (routes.first(), routes.last()) {
            if last.entry.prefix.as_str() < root {
                routes = &[];
            } else if first.entry.prefix.as_str() < root {
                let start = routes.partition_point(|r| r.entry.prefix.as_str() < root);
                routes = &routes[start..];
            }
        }
        routes
            .iter()
            .take_while(move |r| r.entry.prefix.starts_with(root))
    }
}

/// Inputs shared by all views advertised during one gossip round. Each accepted
/// view belongs to one physical peer and is immutable until its replacement.
#[derive(Default)]
pub(super) struct PrefixGossip {
    cursor: usize,
    direct: HashSet<String>,
    publications: BTreeMap<String, u64>,
    views: Vec<Arc<View>>,
    sent_to: HashSet<usize>,
}

impl PrefixGossip {
    fn transit_routes(
        &self,
        target: usize,
        recipient: &str,
        slots: usize,
        after: Option<&str>,
    ) -> Vec<&Route> {
        if slots == 0 {
            return Vec::new();
        }
        let mut best: Vec<&Route> = Vec::with_capacity(slots);
        let mut merged = Vec::with_capacity(slots);
        for (index, view) in self.views.iter().enumerate() {
            if index == target {
                continue;
            }
            let start = after.map_or(0, |prefix| {
                view.routes
                    .partition_point(|route| route.entry.prefix.as_str() <= prefix)
            });
            let candidates = &view.routes[start..];
            let Some(first) = candidates.first() else {
                continue;
            };
            // An equal boundary may still supply a better path at capacity.
            if best.len() == slots && first.entry.prefix > best[slots - 1].entry.prefix {
                continue;
            }
            let mut retained = best.iter().copied().peekable();
            merged.clear();
            for route in candidates {
                while retained
                    .peek()
                    .is_some_and(|r| r.entry.prefix < route.entry.prefix)
                {
                    merged.push(retained.next().unwrap());
                    if merged.len() == slots {
                        break;
                    }
                }
                if merged.len() == slots {
                    break;
                }
                let existing = retained.next_if(|r| r.entry.prefix == route.entry.prefix);
                let chosen = if existing.is_none_or(|old| route.entry.preferred_to(&old.entry))
                    && route.path.len() < MAX_HOPS
                    && !route.path.iter().any(|hop| hop == recipient)
                    && !crate::ingress::target_node(&route.entry.prefix)
                        .is_some_and(|node| self.direct.contains(node))
                {
                    Some(route)
                } else {
                    existing
                };
                merged.extend(chosen);
                if merged.len() == slots {
                    break;
                }
            }
            merged.extend(retained.take(slots - merged.len()));
            std::mem::swap(&mut best, &mut merged);
        }
        best
    }

    fn refresh(
        &mut self,
        direct: HashSet<String>,
        publications: &BTreeMap<String, u64>,
        views: Vec<Arc<View>>,
    ) {
        if self.direct != direct
            || self.publications != *publications
            || self.views.len() != views.len()
            || self
                .views
                .iter()
                .zip(&views)
                .any(|(a, b)| !Arc::ptr_eq(a, b))
        {
            self.sent_to.clear();
            self.direct = direct;
            self.publications.clone_from(publications);
            self.views = views;
        }
    }
}

fn digest(routes: &[Route]) -> u64 {
    digest_entries(routes.iter().map(|route| &route.entry))
}

pub(crate) struct PeerRoutes {
    max_routes: usize,
    received: Mutex<Arc<View>>,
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
            *previous = Arc::new(view);
        } else if view.sequence == previous.sequence && view.routes != previous.routes {
            return false;
        }
        true
    }

    fn send(&self, routes: Vec<Route>, sender: &FrameSender, template: &Frame) -> bool {
        let mut sent = self.sent.lock().unwrap();
        if routes == sent.routes {
            return true;
        }
        let Some(sequence) = sent.sequence.checked_add(1) else {
            sender.close();
            return false;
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
        let mut frame = template.clone();
        frame.payload = payload.into();
        if sender.send_frame_sync(frame).is_ok() {
            *sent = next;
            true
        } else {
            false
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
        let node = crate::ingress::target_node(path)?;
        let root = &path[.."parrot://".len() + node.len() + 1];
        // A newer live generation shadows older ones, even if it did not
        // negotiate prefix routes. Borrow IDs only while selecting links.
        let peers: Vec<_> = {
            let links = self.links.read().unwrap();
            let mut seen = HashSet::with_capacity(links.len());
            links
                .iter()
                .rev()
                .filter(|link| !link.sender.is_closed() && seen.insert(link.node_id()))
                .filter(|link| link.sender.prefix_routes.is_some())
                .cloned()
                .collect()
        };
        // A contended peer view must not hold up connection registration or retirement.
        let mut best: Option<(RouteEntry, &FrameSender)> = None;
        for link in &peers {
            let state = link.sender.prefix_routes.as_ref().unwrap();
            let view = state.received.lock().unwrap();
            for route in view.routes_for_node(root).filter(|r| r.matches(path)) {
                if best.as_ref().is_none_or(|(b, _)| {
                    route.entry.prefix.len() > b.prefix.len()
                        || (route.entry.prefix.len() == b.prefix.len()
                            && route.entry.preferred_to(b))
                }) {
                    best = Some((route.entry.clone(), &link.sender));
                }
            }
        }
        best.map(|(entry, peer)| (entry, peer.clone()))
    }

    /// Inspect the live learned prefix used when there is no direct connection.
    pub fn learned_prefix_route(&self, path: &str) -> Option<RouteEntry> {
        self.learned_route(path).map(|(entry, _)| entry)
    }

    pub(super) fn prefix_sender(&self, path: &str) -> Option<FrameSender> {
        self.learned_route(path).map(|(_, peer)| peer)
    }

    pub(super) fn gossip_prefix_routes(&self, round: &mut PrefixGossip, template: &Frame) {
        if !self.is_relay_endpoint() || self.config.swim.gossip_fanout == 0 {
            return;
        }
        let (direct, mut peers) = self.prefix_peers();
        peers.retain(|peer| self.config.security.control_policy().allows_cluster(peer));
        // A position identifies the same recipient only while the sorted vector
        // contains the same physical views. Reconnection creates a fresh view.
        peers.sort_unstable_by(|a, b| a.node_id().cmp(b.node_id()));
        let views = peers
            .iter()
            .map(|p| {
                p.prefix_routes
                    .as_ref()
                    .unwrap()
                    .received
                    .lock()
                    .unwrap()
                    .clone()
            })
            .collect();
        round.refresh(
            direct,
            &self.prefix_publications.lock().unwrap().prefixes,
            views,
        );
        if peers.is_empty() {
            return;
        }
        let fanout = peers.len().min(self.config.swim.gossip_fanout);
        let start = round.cursor % peers.len();
        for i in 0..fanout {
            let target = (start + i) % peers.len();
            if !round.sent_to.contains(&target)
                && self.send_prefix_routes(&peers[target], template, round, target)
            {
                round.sent_to.insert(target);
            }
        }
        round.cursor = (start + fanout) % peers.len();
    }

    fn send_prefix_routes(
        &self,
        sender: &FrameSender,
        template: &Frame,
        round: &PrefixGossip,
        target: usize,
    ) -> bool {
        let id = &self.config.node_id;
        let state = sender.prefix_routes.as_ref().unwrap();
        let mut routes = Vec::new();
        let mut budget = MAX_BYTES - 64;
        // Reserve space for our attached workers before offering transit paths.
        // A full mesh must still advertise every local worker to each neighbor.
        for (prefix, version) in &round.publications {
            if routes.len() == state.max_routes {
                break;
            }
            if crate::ingress::target_node(prefix)
                .is_some_and(|n| round.direct.contains(n) && n != sender.node_id())
            {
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
        let local_count = routes.len();
        let mut page_size = state.max_routes - local_count;
        let mut after = None;
        while routes.len() < state.max_routes && budget >= 64 {
            let page = round.transit_routes(target, sender.node_id(), page_size, after);
            let last = page.last().map(|route| route.entry.prefix.as_str());
            let exhausted = page.len() < page_size;
            for selected in page {
                // Replace the old next hop and append the local ID to the path.
                let size =
                    selected.wire_budget() - selected.entry.next_hop.len() + 2 * id.len() + 9;
                if let Some(remaining) = budget.checked_sub(size) {
                    let mut route = selected.clone();
                    route.path.push(id.clone());
                    route.entry.next_hop.clone_from(id);
                    route.entry.cost += 1;
                    debug_assert_eq!(size, route.wire_budget());
                    routes.push(route);
                    budget = remaining;
                    if routes.len() == state.max_routes {
                        break;
                    }
                }
            }
            if exhausted {
                break;
            }
            // An oversized route consumes no slot. Continue strictly after the
            // last prefix examined, even if the entire page exceeded the budget.
            after = last;
            page_size = state.max_routes;
        }
        if routes.len() > local_count {
            routes.sort_unstable_by(|a, b| a.entry.prefix.cmp(&b.entry.prefix));
        }
        state.send(routes, sender, template)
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

    struct Empty;
    #[async_trait::async_trait]
    impl crate::ingress::LocalLookup for Empty {
        async fn lookup(&self, _: &str) -> Option<parrot_api::types::BoxedActorRef> {
            None
        }
    }

    #[tokio::test]
    async fn newest_live_connection_owns_its_prefix_view() {
        let system =
            RemoteActorSystem::new(super::super::RemoteConfig::mem("hub"), Arc::new(Empty))
                .unwrap();
        let add_link = |sender: &FrameSender| {
            system
                .links
                .write()
                .unwrap()
                .push(Arc::new(super::super::Link {
                    address: crate::node::NodeAddr::mem(sender.node_id()),
                    sender: sender.clone(),
                    status: Arc::default(),
                    role: TopologyRole::Border,
                    dial_addr: None,
                    directory_route: None,
                }));
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let mut first = FrameSender::new(tx.clone(), "border");
        let state = Arc::new(PeerRoutes::new(false));
        let routes = vec![route()];
        let view = View {
            sequence: 1,
            digest: digest(&routes),
            routes,
        };
        let bytes = bincode::serde::encode_to_vec(view, bincode::config::standard()).unwrap();
        assert!(state.receive(&bytes, "border", "hub"));
        first.prefix_routes = Some(state);
        add_link(&first);
        let path = "parrot://worker/echo/child";
        assert!(system.prefix_sender(path).unwrap().same_connection(&first));

        let mut newer = FrameSender::new(tx.clone(), "border");
        newer.prefix_routes = Some(Arc::new(PeerRoutes::new(false)));
        add_link(&newer);
        assert!(system.prefix_sender(path).is_none());
        newer.close();
        assert!(system.prefix_sender(path).unwrap().same_connection(&first));

        let legacy = FrameSender::new(tx, "border");
        add_link(&legacy);
        assert!(system.prefix_sender(path).is_none());
        legacy.close();
        assert!(system.prefix_sender(path).unwrap().same_connection(&first));
        first.close();
        assert!(system.prefix_sender(path).is_none());
        system.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_long_transit_prefix_cannot_hide_a_later_route_that_fits() {
        let system =
            RemoteActorSystem::new(super::super::RemoteConfig::mem("hub"), Arc::new(Empty))
                .unwrap();
        let mut round = PrefixGossip::default();
        round.direct.insert("attached".into());
        for n in 0..63 {
            let prefix = format!(
                "parrot://attached/user/{n:02}/{}tail",
                "segment/".repeat(115)
            );
            assert_eq!(destination(&prefix), Some("attached"));
            round.publications.insert(prefix, n + 1);
        }
        let mut oversized = route();
        oversized.entry.prefix = format!("parrot://a/user/{}tail", "segment/".repeat(250));
        let short = route();
        round.views.push(Arc::new(View::default()));
        round.views.push(Arc::new(View {
            routes: vec![oversized, short.clone()],
            ..Default::default()
        }));
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let mut sender = FrameSender::new(tx, "consumer");
        sender.prefix_routes = Some(Arc::new(PeerRoutes::new(false)));
        let template =
            crate::admin::reply_frame(0, "", &crate::admin::AdminReply::Stopped { req_id: 0 });
        assert!(system.send_prefix_routes(&sender, &template, &round, 0));
        let frame = rx.try_recv().unwrap();
        assert!(frame.payload.len() <= MAX_BYTES + 1);
        let peer = PeerRoutes::new(false);
        assert!(peer.receive(&frame.payload[1..], "hub", "consumer"));
        let view = peer.received.lock().unwrap();
        assert!(
            view.routes
                .iter()
                .any(|r| r.entry.prefix == short.entry.prefix),
            "the small transit route must fill the remaining publication slot"
        );
        assert_eq!(view.routes.len(), LEGACY_ROUTE_PREFIXES);
    }

    #[test]
    fn transit_merge_preserves_preference_at_capacity_and_falls_back_on_withdrawal() {
        let via = |prefix: &str, version, hops: &[&str]| Route {
            entry: RouteEntry {
                prefix: format!("parrot://{prefix}/"),
                version,
                next_hop: hops.last().unwrap().to_string(),
                cost: hops.len() as u32,
            },
            path: hops.iter().map(|hop| hop.to_string()).collect(),
        };
        let view = |routes| {
            Arc::new(View {
                routes,
                ..Default::default()
            })
        };
        let a = via("a", 1, &["first"]);
        let b = via("b", 1, &["first"]);
        let better_b = via("b", 2, &["second"]);
        let mut round = PrefixGossip {
            direct: HashSet::from(["attached".into()]),
            views: vec![
                view(vec![a.clone(), b.clone()]),
                view(vec![better_b.clone(), via("c", 1, &["second"])]),
                view(vec![
                    via("a", 3, &["receiver", "third"]),
                    via("attached", 1, &["third"]),
                ]),
                view(vec![via("a", 4, &["receiver"])]),
            ],
            ..Default::default()
        };
        assert!(round.transit_routes(3, "receiver", 0, None).is_empty());
        assert_eq!(
            round.transit_routes(3, "receiver", 2, None),
            [&a, &better_b]
        );
        round.views[1] = view(vec![]);
        assert_eq!(round.transit_routes(3, "receiver", 256, None), [&a, &b]);
    }

    #[test]
    fn sorted_lookup_keeps_all_subtrees_and_excludes_similarly_named_nodes() {
        let mut view = View::default();
        for prefix in [
            "parrot://node-1/",
            "parrot://node-1/user/a",
            "parrot://node-10/",
            "parrot://node/",
            "parrot://node/user/a",
            "parrot://node/user/ab",
            "parrot://node/user/b",
            "parrot://other/",
        ] {
            let mut r = route();
            r.entry.prefix = prefix.to_owned();
            view.routes.push(r);
        }
        view.routes
            .sort_by(|a, b| a.entry.prefix.cmp(&b.entry.prefix));
        for node in ["absent", "node", "node-1", "node-10", "other", "zzz"] {
            let root = format!("parrot://{node}/");
            for tail in ["", "user/a", "user/a/child", "user/abc", "user/b"] {
                let path = format!("{root}{tail}");
                let expected: Vec<_> = view.routes.iter().filter(|r| r.matches(&path)).collect();
                let actual: Vec<_> = view
                    .routes_for_node(&root)
                    .filter(|r| r.matches(&path))
                    .collect();
                assert_eq!(actual, expected, "{path}");
            }
        }
    }

    #[test]
    fn lookup_includes_subtrees_at_view_boundaries_without_a_root_publication() {
        let mut view = View::default();
        assert_eq!(view.routes_for_node("parrot://a/").count(), 0);
        for prefix in ["parrot://a/only", "parrot://b/one", "parrot://b/two"] {
            let mut r = route();
            r.entry.prefix = prefix.into();
            view.routes.push(r);
        }
        for (root, count) in [
            ("parrot://0/", 0),
            ("parrot://a/", 1),
            ("parrot://aa/", 0),
            ("parrot://b/", 2),
            ("parrot://z/", 0),
        ] {
            assert_eq!(view.routes_for_node(root).count(), count, "{root}");
        }
    }

    #[test]
    fn gossip_reuses_only_the_same_publications_members_and_physical_peer_views() {
        let mut round = PrefixGossip::default();
        let mut direct = HashSet::from(["worker".to_owned(), "border".to_owned()]);
        let mut published = BTreeMap::from([("parrot://worker/".to_owned(), 1)]);
        let peer = PeerRoutes::new(true);
        let initial = peer.received.lock().unwrap().clone();
        round.refresh(direct.clone(), &published, vec![initial.clone()]);
        assert!(round.sent_to.is_empty());
        round.sent_to.insert(0);
        round.refresh(direct.clone(), &published, vec![initial.clone()]);
        assert!(round.sent_to.contains(&0));

        direct.remove("worker");
        direct.insert("replacement".to_owned());
        round.refresh(direct.clone(), &published, vec![initial.clone()]);
        assert!(round.sent_to.is_empty());
        round.sent_to.insert(0);
        published.clear();
        round.refresh(direct.clone(), &published, vec![initial]);
        assert!(round.sent_to.is_empty());

        // Same node identity, but its replacement link starts with an empty view.
        round.sent_to.insert(0);
        let replacement = PeerRoutes::new(true);
        round.refresh(
            direct.clone(),
            &published,
            vec![replacement.received.lock().unwrap().clone()],
        );
        assert!(round.sent_to.is_empty());
        round.sent_to.insert(0);
        let routes = vec![route()];
        let view = View {
            sequence: 1,
            digest: digest(&routes),
            routes,
        };
        let body = bincode::serde::encode_to_vec(view, bincode::config::standard()).unwrap();
        assert!(replacement.receive(&body, "border", "consumer"));
        round.refresh(
            direct.clone(),
            &published,
            vec![replacement.received.lock().unwrap().clone()],
        );
        assert!(round.sent_to.is_empty());
        round.sent_to.insert(0);
        assert!(replacement.receive(&body, "border", "consumer"));
        round.refresh(
            direct,
            &published,
            vec![replacement.received.lock().unwrap().clone()],
        );
        assert!(round.sent_to.contains(&0));
    }

    #[test]
    fn full_writer_retries_withdrawal_and_late_snapshot_cannot_resurrect_it() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let sender = FrameSender::new(tx, "consumer");
        let outgoing = PeerRoutes::new(false);
        let incoming = PeerRoutes::new(false);
        let template =
            crate::admin::reply_frame(0, "", &crate::admin::AdminReply::Stopped { req_id: 0 });
        assert!(outgoing.send(vec![route()], &sender, &template));
        // Leave the publication in the only queue slot during withdrawal.
        assert!(!outgoing.send(Vec::new(), &sender, &template));
        let first = rx.try_recv().unwrap().payload;
        assert!(incoming.receive(&first[1..], "border", "consumer"));
        assert_eq!(incoming.received.lock().unwrap().routes, [route()]);
        assert!(outgoing.send(Vec::new(), &sender, &template));
        let withdrawn = rx.try_recv().unwrap().payload;
        assert!(incoming.receive(&withdrawn[1..], "border", "consumer"));
        assert!(incoming.receive(&first[1..], "border", "consumer"));
        assert!(incoming.received.lock().unwrap().routes.is_empty());
        assert!(outgoing.send(Vec::new(), &sender, &template));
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
