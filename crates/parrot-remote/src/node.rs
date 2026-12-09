//! 职责：NodeId/NodeAddr/NodeTable——静态种子表 + 连接状态机（DEV_01 §3.7 / 05 §2.3）。
//!
//! Static seeds, discovered membership endpoints and live connections retain
//! separate ownership; the system periodically projects SWIM membership here.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use crate::error::RemoteError;

pub type NodeId = String;

/// 节点地址（scheme 由 Transport 解释；P1 = "tcp"）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NodeAddr {
    pub node_id: NodeId,
    /// Explicit IDs must match HELLO; bare discovery endpoints may learn the ID
    /// only on unauthenticated transports. mTLS always requires an explicit ID.
    pub identity_is_explicit: bool,
    pub scheme: String,
    pub addr: SocketAddr,
}

impl std::str::FromStr for NodeAddr {
    type Err = String;
    /// Numeric IP endpoints or "mem://node"; DNS requires async config resolution.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_endpoint(&parrot_config::endpoint::SeedEndpoint::parse(s, "tcp")?)
    }
}

impl NodeAddr {
    pub(crate) fn from_endpoint(
        endpoint: &parrot_config::endpoint::SeedEndpoint,
    ) -> Result<Self, String> {
        if endpoint.scheme == "mem" {
            return Ok(Self::mem(&endpoint.node_id));
        }
        let addr = endpoint
            .socket_addr()
            .ok_or("hostname requires RemoteConfig::from_resolved_async")?;
        Ok(Self {
            node_id: endpoint.node_id.clone(),
            identity_is_explicit: endpoint.identity_is_explicit,
            scheme: endpoint.scheme.into(),
            addr,
        })
    }

    pub fn tcp(node_id: impl Into<String>, addr: SocketAddr) -> Self {
        Self {
            node_id: node_id.into(),
            identity_is_explicit: true,
            scheme: "tcp".into(),
            addr,
        }
    }

    /// QUIC 载体（K3）——地址语义与 TCP 同（UDP 端口）。
    pub fn quic(node_id: impl Into<String>, addr: SocketAddr) -> Self {
        Self {
            node_id: node_id.into(),
            identity_is_explicit: true,
            scheme: "quic".into(),
            addr,
        }
    }

    /// mem 载体占位地址（进程内端点表寻址按 node_id，无真实端口）。
    pub fn mem(node_id: impl Into<String>) -> Self {
        Self {
            node_id: node_id.into(),
            identity_is_explicit: true,
            scheme: "mem".into(),
            addr: "0.0.0.0:0".parse().unwrap(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum NodeState {
    Disconnected = 0,
    Connecting = 1,
    Connected = 2,
}

/// 连接状态（原子；is_alive 弱一致读）。
#[derive(Default)]
pub struct NodeStatus {
    state: AtomicU8,
}

impl NodeStatus {
    pub fn get(&self) -> NodeState {
        match self.state.load(Ordering::Acquire) {
            2 => NodeState::Connected,
            1 => NodeState::Connecting,
            _ => NodeState::Disconnected,
        }
    }
    pub fn set(&self, s: NodeState) {
        self.state.store(s as u8, Ordering::Release);
    }
}

/// A known destination may still require DNS before it has a socket address.
/// This is distinct from connection liveness and does not trigger resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeEndpoint {
    Address(NodeAddr),
    Dns {
        node_id: NodeId,
        scheme: String,
        host: String,
        port: u16,
    },
}
impl From<NodeAddr> for NodeEndpoint {
    fn from(address: NodeAddr) -> Self {
        Self::Address(address)
    }
}
impl NodeEndpoint {
    pub fn node_id(&self) -> &str {
        match self {
            Self::Address(a) => &a.node_id,
            Self::Dns { node_id, .. } => node_id,
        }
    }
    pub fn scheme(&self) -> &str {
        match self {
            Self::Address(a) => &a.scheme,
            Self::Dns { scheme, .. } => scheme,
        }
    }
    // The caller has already matched the node ID and checked liveness. A DNS
    // and numeric routes reuse the exact spelling that passed validation.
    fn matches_advertisement(
        &self,
        wire: &crate::swim::NodeAddrWire,
        numeric_host: Option<&str>,
    ) -> bool {
        if self.scheme() != wire.scheme {
            return false;
        }
        match self {
            Self::Dns { host, port, .. } => host == &wire.host && *port == wire.port,
            Self::Address(address) if address.scheme == "mem" => true,
            Self::Address(address) => {
                address.addr.port() == wire.port && numeric_host == Some(wire.host.as_str())
            }
        }
    }

    pub fn address(&self) -> Option<&NodeAddr> {
        match self {
            Self::Address(a) => Some(a),
            Self::Dns { .. } => None,
        }
    }
}

/// Node routes retain separate ownership for configured seeds, active
/// connections, and replaceable membership discoveries.
#[derive(Default)]
struct NodeRecord {
    seed: Option<NodeAddr>,
    configured_dns: Option<NodeEndpoint>,
    connection: Option<NodeAddr>,
    discovered: Option<NodeEndpoint>,
    // Only endpoints validated by member_route receive a projection stamp.
    last_projection: Option<bool>,
    numeric_host: Option<Box<str>>,
    status: Arc<NodeStatus>,
}
impl NodeRecord {
    fn address(&self) -> Option<&NodeAddr> {
        self.discovered
            .as_ref()
            .and_then(NodeEndpoint::address)
            .or(self.seed.as_ref())
            .or(self.connection.as_ref())
    }
}
#[derive(Default)]
struct NodeRecords {
    entries: HashMap<NodeId, NodeRecord>,
    discovery_count: usize,
    projection: bool,
}

#[derive(Default)]
pub struct NodeTable {
    nodes: Mutex<NodeRecords>,
    projection_skips: Mutex<Vec<usize>>,
}

impl NodeTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_seed(&self, addr: NodeAddr) {
        self.nodes
            .lock()
            .unwrap()
            .entries
            .entry(addr.node_id.clone())
            .or_default()
            .seed
            .get_or_insert(addr);
    }

    /// Configured DNS ownership survives connection and membership retirement.
    pub(crate) fn add_dns_seed(&self, endpoint: NodeEndpoint) {
        debug_assert!(matches!(endpoint, NodeEndpoint::Dns { .. }));
        self.nodes
            .lock()
            .unwrap()
            .entries
            .entry(endpoint.node_id().to_owned())
            .or_default()
            .configured_dns
            .get_or_insert(endpoint);
    }

    pub(crate) fn connected(&self, addr: NodeAddr) {
        let mut nodes = self.nodes.lock().unwrap();
        let record = nodes.entries.entry(addr.node_id.clone()).or_default();
        record.connection = Some(addr);
        record.status.set(NodeState::Connected);
    }

    pub(crate) fn disconnected(&self, node: &str) {
        let mut nodes = self.nodes.lock().unwrap();
        if let Some(record) = nodes.entries.get_mut(node) {
            record.connection = None;
            record.status.set(NodeState::Disconnected);
            if record.address().is_none()
                && record.discovered.is_none()
                && record.configured_dns.is_none()
            {
                nodes.entries.remove(node);
            }
        }
    }

    /// Apply a complete SWIM view under one table lock. Recheck the caller's
    /// admission policy even when a previously validated endpoint can be reused.
    pub(crate) fn project_members(
        &self,
        membership: &crate::swim::Membership,
        include: impl Fn(&crate::swim::Member) -> bool,
        admit: impl Fn(&NodeEndpoint) -> bool,
    ) {
        use crate::swim::member_route;
        // Count gaps in a clone of the same immutable map iterator. Keeping
        // the offsets lets us reuse storage without retaining member references.
        let mut view = membership.members.iter();
        let mut skips = self.projection_skips.lock().unwrap();
        skips.clear();
        let mut skipped = 0;
        for (id, member) in view.clone() {
            if member.advertises_route() && id == &member.node_id && include(member) {
                skips.push(skipped);
                skipped = 0;
            } else {
                skipped += 1;
            }
        }
        let mut nodes = self.nodes.lock().unwrap();
        if skips.is_empty() && nodes.discovery_count == 0 {
            return;
        }
        let stamp = !nodes.projection;
        let mut retained = 0;
        let mut published = 0;
        for &skip in skips.iter() {
            let (_, member) = view.nth(skip).expect("offset from this membership view");
            let wire = &member.addr;
            if let Some(record) = nodes.entries.get_mut(&member.node_id) {
                if let Some(current) = record.discovered.as_ref().filter(|endpoint| {
                    record.last_projection.is_some()
                        && endpoint.matches_advertisement(wire, record.numeric_host.as_deref())
                }) {
                    if admit(current) {
                        record.last_projection = Some(stamp);
                        retained += 1;
                        published += 1;
                    }
                    continue;
                }
            }
            if let Some(route) = member_route(member).filter(&admit) {
                let record = nodes.entries.entry(member.node_id.clone()).or_default();
                record.numeric_host = route
                    .address()
                    .filter(|addr| addr.scheme != "mem")
                    .map(|_| wire.host.as_str().into());
                retained += usize::from(record.discovered.replace(route).is_some());
                record.last_projection = Some(stamp);
                published += 1;
            }
        }
        // Each accepted ID occurs once in the membership map. Sweep only when
        // an old discovery was absent or rejected, including one-for-one swaps.
        if retained != nodes.discovery_count {
            nodes.entries.retain(|_, record| {
                if record.last_projection == Some(stamp) {
                    return true;
                }
                record.numeric_host = None;
                record.last_projection = None;
                record.discovered = None;
                record.seed.is_some()
                    || record.connection.is_some()
                    || record.configured_dns.is_some()
            });
        }
        nodes.projection = stamp;
        nodes.discovery_count = published;
    }

    /// Replace this source's complete snapshot. Expiry/removal retires only
    /// discoveries, never caller-owned seeds or a still-active physical link.
    pub(crate) fn reconcile_membership(&self, routes: Vec<NodeEndpoint>) {
        let mut nodes = self.nodes.lock().unwrap();
        for record in nodes.entries.values_mut() {
            record.discovered = None;
            record.numeric_host = None;
            record.last_projection = None;
        }
        let mut published = 0;
        for route in routes {
            let id = route.node_id().to_owned();
            let record = nodes.entries.entry(id).or_default();
            published += usize::from(record.discovered.replace(route).is_none());
        }
        nodes.discovery_count = published;
        nodes.entries.retain(|_, record| {
            record.address().is_some()
                || record.discovered.is_some()
                || record.configured_dns.is_some()
        });
    }

    pub(crate) fn discovered(&self, node: &str) -> Option<NodeEndpoint> {
        self.nodes
            .lock()
            .unwrap()
            .entries
            .get(node)?
            .discovered
            .clone()
    }

    /// Numeric discovery, seed, or active connection address; None for unresolved DNS.
    pub fn get(&self, node_id: &str) -> Option<(NodeAddr, Arc<NodeStatus>)> {
        let nodes = self.nodes.lock().unwrap();
        let record = nodes.entries.get(node_id)?;
        Some((record.address()?.clone(), record.status.clone()))
    }
    /// Known identity, including an unresolved hostname. Use get for a socket.
    pub fn contains(&self, node_id: &str) -> bool {
        self.nodes.lock().unwrap().entries.contains_key(node_id)
    }
    /// Preferred advertised endpoint, without performing DNS or opening a socket.
    pub fn endpoint(&self, node_id: &str) -> Option<NodeEndpoint> {
        let nodes = self.nodes.lock().unwrap();
        let record = nodes.entries.get(node_id)?;
        record
            .discovered
            .clone()
            .or_else(|| record.configured_dns.clone())
            .or_else(|| record.address().cloned().map(NodeEndpoint::Address))
    }
    /// All known preferred endpoints, including unresolved hostnames.
    pub fn endpoints(&self) -> Vec<NodeEndpoint> {
        self.nodes
            .lock()
            .unwrap()
            .entries
            .values()
            .filter_map(|record| {
                record
                    .discovered
                    .clone()
                    .or_else(|| record.configured_dns.clone())
                    .or_else(|| record.address().cloned().map(NodeEndpoint::Address))
            })
            .collect()
    }
    /// Available numeric addresses only; unresolved DNS identities are omitted.
    pub fn list(&self) -> Vec<NodeAddr> {
        self.nodes
            .lock()
            .unwrap()
            .entries
            .values()
            .filter_map(|record| record.address().cloned())
            .collect()
    }
    pub fn len(&self) -> usize {
        self.nodes.lock().unwrap().entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.nodes.lock().unwrap().entries.is_empty()
    }
    pub fn require(&self, node_id: &str) -> Result<(NodeAddr, Arc<NodeStatus>), RemoteError> {
        self.get(node_id).ok_or_else(|| {
            if self.contains(node_id) {
                RemoteError::Transport(format!("node {node_id} requires DNS resolution"))
            } else {
                RemoteError::UnknownNode(node_id.to_string())
            }
        })
    }
}

/// Extract the validated node identity, also accepting a node-only URI.
pub fn node_of_path(path: &str) -> Option<&str> {
    split_node_address(path).map(|(node, _)| node)
}

/// Keep the leading slash of the actor path. An empty suffix denotes a node-only URI.
pub(crate) fn split_node_address(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("parrot://")?;
    let (node, suffix) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    parrot_config::endpoint::validate_node_id(node).ok()?;
    Some((node, suffix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejecting_a_membership_view_leaves_the_table_available_to_route_readers() {
        use crate::swim::{Member, MemberStatus, Membership};
        let table = NodeTable::new();
        let seed = NodeAddr::tcp("seed", "127.0.0.1:9001".parse().unwrap());
        table.add_seed(seed.clone());
        let mut members = Membership::new(0);
        let peer = NodeAddr::tcp("peer", "127.0.0.1:9002".parse().unwrap());
        members.members.insert(
            peer.node_id.clone(),
            Member {
                node_id: peer.node_id.clone(),
                addr: (&peer).into(),
                status: MemberStatus::Alive,
                incarnation: 1,
                status_until_ms: 0,
                metadata: Default::default(),
            },
        );
        table.reconcile_membership(vec![peer.clone().into()]);
        let reject = |_: &Member| {
            assert!(
                table.nodes.try_lock().is_ok(),
                "membership scan blocked seed lookups"
            );
            false
        };
        table.project_members(&members, reject, |_| {
            panic!("rejected member reached admission")
        });
        assert_eq!(table.endpoint("seed"), Some(seed.into()));
        assert!(
            !table.contains("peer"),
            "an empty view must withdraw the old discovery"
        );
        table.project_members(&members, |_| true, |_| true);
        assert_eq!(table.endpoint("peer"), Some(peer.clone().into()));
        members.members.get_mut("peer").unwrap().addr.port = 0;
        table.project_members(&members, |_| true, |_| true);
        assert!(
            !table.contains("peer"),
            "a withdrawn listener must retire its route"
        );
    }

    #[test]
    fn mixed_membership_selection_keeps_route_readers_unblocked() {
        use crate::swim::{Member, MemberStatus, Membership};
        let table = NodeTable::new();
        let mut members = Membership::new(0);
        for id in ["seed", "peer", "filtered"] {
            let addr = NodeAddr::tcp(id, "127.0.0.1:9000".parse().unwrap());
            members.members.insert(
                id.to_owned(),
                Member {
                    node_id: id.to_owned(),
                    addr: (&addr).into(),
                    status: MemberStatus::Alive,
                    incarnation: 1,
                    status_until_ms: 0,
                    metadata: Default::default(),
                },
            );
            if id == "seed" {
                table.add_seed(addr);
            }
        }
        table.project_members(
            &members,
            |member| {
                let records = table
                    .nodes
                    .try_lock()
                    .expect("route readers blocked during selection");
                assert!(records.entries["seed"].seed.is_some());
                member.node_id != "filtered"
            },
            |_| true,
        );
        assert!(table.discovered("seed").is_some());
        assert!(table.discovered("peer").is_some());
        assert!(!table.contains("filtered"));
    }

    #[test]
    fn equal_size_membership_replacement_retires_old_ids_and_preserves_seed_ownership() {
        use crate::swim::{Member, MemberStatus, Membership};
        let table = NodeTable::new();
        let endpoint = |id: &str| NodeAddr::tcp(id, "127.0.0.1:9000".parse().unwrap());
        let seed = endpoint("old");
        table.add_seed(seed.clone());
        // A snapshot may report an ID repeatedly. Only one discovery is owned.
        table.reconcile_membership(vec![seed.clone().into(), seed.clone().into()]);
        let mut m = Membership::new(0);
        for id in ["old", "new", "next", "old"] {
            m.members.clear();
            m.members.insert(
                id.into(),
                Member {
                    node_id: id.into(),
                    addr: (&endpoint(id)).into(),
                    status: MemberStatus::Alive,
                    incarnation: 1,
                    status_until_ms: 0,
                    metadata: Default::default(),
                },
            );
            table.project_members(&m, |_| true, |_| true);
            for peer in ["old", "new", "next"] {
                assert_eq!(table.discovered(peer).is_some(), peer == id);
            }
            assert_eq!(table.get("old").unwrap().0, seed);
        }
        m.members.clear();
        table.project_members(&m, |_| true, |_| true);
        assert_eq!(table.len(), 1);
        assert_eq!(table.get("old").unwrap().0, seed);
        assert!(table.discovered("old").is_none());
    }

    #[test]
    fn warm_projection_rechecks_policy_and_replaces_changed_or_invalid_routes() {
        use crate::swim::{Member, MemberStatus, NodeAddrWire};
        let table = NodeTable::new();
        let seed = NodeAddr::tcp("peer", "127.0.0.1:1234".parse().unwrap());
        table.add_seed(seed.clone());
        let mut peer = Member {
            node_id: "peer".into(),
            addr: NodeAddrWire {
                node_id: "peer".into(),
                scheme: "tcp".into(),
                host: "192.0.2.10".into(),
                port: 9001,
            },
            status: MemberStatus::Alive,
            incarnation: 1,
            status_until_ms: 0,
            metadata: Default::default(),
        };
        let apply = |peer: &Member, allow_numeric: bool| {
            let mut members = crate::swim::Membership::new(0);
            members.members.insert(peer.node_id.clone(), peer.clone());
            table.project_members(
                &members,
                |_| true,
                |route| allow_numeric || route.address().is_none(),
            );
        };
        apply(&peer, true);
        let (_, status) = table.get("peer").unwrap();
        assert_eq!(table.get("peer").unwrap().0.addr.port(), 9001);
        apply(&peer, false);
        assert_eq!(table.get("peer").unwrap().0, seed);
        for host in ["2001:db8::1", "2001:0db8:0:0:0:0:0:1", "2001:db8::2"] {
            peer.addr.host = host.into();
            apply(&peer, true);
            assert_eq!(
                table.get("peer").unwrap().0.addr.ip(),
                host.parse::<std::net::IpAddr>().unwrap()
            );
        }
        peer.addr.host = "::".into();
        apply(&peer, true);
        assert!(table.discovered("peer").is_none());
        peer.addr.host = "worker.example".into();
        apply(&peer, false);
        assert!(
            matches!(table.discovered("peer"), Some(NodeEndpoint::Dns { host, .. }) if host == "worker.example")
        );
        peer.addr.host = "other.example".into();
        peer.addr.port = 9010;
        apply(&peer, false);
        assert!(
            matches!(table.discovered("peer"), Some(NodeEndpoint::Dns { host, port: 9010, .. }) if host == "other.example")
        );
        peer.addr.node_id = "mismatch".into();
        apply(&peer, true);
        assert_eq!(table.endpoint("peer"), Some(seed.into()));
        assert!(Arc::ptr_eq(&status, &table.get("peer").unwrap().1));
    }

    #[test]
    fn node_table_lifecycle() {
        let t = NodeTable::new();
        let addr: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        t.add_seed(NodeAddr::tcp("a", addr));
        assert!(t.contains("a"));
        assert!(!t.contains("b"));
        let (a, status) = t.require("a").unwrap();
        assert_eq!(a.addr, addr);
        assert_eq!(status.get(), NodeState::Disconnected);
        status.set(NodeState::Connected);
        assert_eq!(status.get(), NodeState::Connected);
        // 重复 add 不覆盖状态
        t.add_seed(NodeAddr::tcp("a", "127.0.0.1:9999".parse().unwrap()));
        let (a2, _) = t.require("a").unwrap();
        assert_eq!(a2.addr, addr);
        assert!(matches!(t.require("zz"), Err(RemoteError::UnknownNode(_))));
    }

    #[test]
    fn path_node_extraction() {
        assert_eq!(node_of_path("parrot://node-1/sys/user/x"), Some("node-1"));
        assert_eq!(node_of_path("/user/local"), None);
        assert_eq!(node_of_path("parrot://node-1"), Some("node-1"));
        assert_eq!(
            node_of_path("parrot://node-1/actix://Echo/42"),
            Some("node-1")
        );
        for path in [
            "parrot://",
            "parrot:///echo",
            "parrot://bad id/echo",
            "parrot://peer?x/echo",
        ] {
            assert_eq!(node_of_path(path), None, "{path}");
        }
    }
    #[test]
    fn dns_identity_is_known_without_a_fabricated_socket_and_retires_independently() {
        let table = NodeTable::new();
        let dns = NodeEndpoint::Dns {
            node_id: "dns".into(),
            scheme: "tcp".into(),
            host: "localhost".into(),
            port: 9000,
        };
        table.reconcile_membership(vec![dns.clone()]);
        assert!(table.contains("dns"));
        assert_eq!(table.len(), 1);
        assert_eq!(table.endpoint("dns"), Some(dns.clone()));
        assert_eq!(table.endpoints(), vec![dns.clone()]);
        assert!(table.get("dns").is_none());
        assert!(table.list().is_empty());
        assert!(table
            .require("dns")
            .err()
            .unwrap()
            .to_string()
            .contains("requires DNS"));
        let socket = NodeAddr::tcp("dns", "127.0.0.1:9000".parse().unwrap());
        table.connected(socket.clone());
        assert_eq!(table.get("dns").unwrap().0, socket);
        table.disconnected("dns");
        assert!(table.contains("dns"));
        assert!(table.get("dns").is_none());
        table.add_seed(socket.clone());
        table.reconcile_membership(Vec::new());
        assert_eq!(table.get("dns").unwrap().0, socket);
        assert_eq!(table.endpoint("dns"), Some(socket.into()));
        let only = NodeTable::new();
        only.reconcile_membership(vec![dns]);
        only.reconcile_membership(Vec::new());
        assert!(only.is_empty());
    }
    #[test]
    fn configured_dns_survives_membership_and_connection_retirement_without_old_ip() {
        let table = NodeTable::new();
        let endpoint = NodeEndpoint::Dns {
            node_id: "peer".into(),
            scheme: "tcp".into(),
            host: "host.test".into(),
            port: 9000,
        };
        table.add_dns_seed(endpoint.clone());
        table.connected(NodeAddr::tcp("peer", "127.0.0.1:9000".parse().unwrap()));
        table.reconcile_membership(vec![NodeAddr::tcp(
            "peer",
            "127.0.0.2:9000".parse().unwrap(),
        )
        .into()]);
        table.reconcile_membership(Vec::new());
        table.disconnected("peer");
        assert_eq!(table.endpoint("peer"), Some(endpoint));
        assert!(table.contains("peer"));
        assert!(table.get("peer").is_none());
    }
}
