// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use crate::{cache::CacheState, node::NodeEndpoint};
use std::sync::Weak;
use std::time::Instant;

pub(super) struct Endpoint {
    authority: FrameSender,
    advertised: String,
}

impl RemoteActorSystem {
    pub(crate) fn set_directory_replicas(&self, group: &str, peers: &[String]) {
        if self.config.topology_role == crate::TopologyRole::Directory {
            self.direct_connections
                .admission
                .directory_replicas
                .set(crate::handshake::DirectoryReplicas::new(
                    group,
                    &self.config.node_id,
                    peers,
                ))
                .expect("Directory identity installed once before transport startup");
        }
    }
    pub(super) fn discovery_gate(&self, node: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut gates = self.discovery_gates.lock().unwrap();
        gates.retain(|_, gate| gate.strong_count() > 0);
        if let Some(gate) = gates.get(node).and_then(Weak::upgrade) {
            return gate;
        }
        let gate = Arc::new(tokio::sync::Mutex::new(()));
        gates.insert(node.to_owned(), Arc::downgrade(&gate));
        gate
    }

    pub(super) fn directory_authority(&self, node: &str) -> Option<FrameSender> {
        if !self.may_dial_business() || self.is_closing() {
            return None;
        }
        let links = self.links.read().unwrap();
        let mut prior = None;
        for link in links
            .iter()
            .rev()
            .filter(|l| l.node_id() == node && !l.sender.is_closed())
        {
            // Explicit and independently discovered connections retain their own lifecycle.
            let route = link.directory_route.as_ref()?;
            prior.get_or_insert(&route.authority);
        }
        let prior = self
            .ingress
            .cached_directory_authority(node)
            .or_else(|| prior.cloned());
        let mut candidates = links
            .iter()
            .rev()
            .filter(|link| {
                link.sender.is_directory_authority()
                    && !link.sender.is_closed()
                    && link.node_id() != node
            })
            .map(|l| &l.sender);
        if let Some(issuer) = prior {
            candidates
                .clone()
                .find(|p| {
                    p.node_id() == issuer.node_id()
                        && p.authentication() == issuer.authentication()
                        && p.directory_scope() == issuer.directory_scope()
                })
                .or_else(|| candidates.find(|p| p.shares_directory(&issuer)))
                .cloned()
                .or(Some(issuer))
        } else {
            candidates.next().cloned()
        }
    }

    fn directory_alternates(&self, issuer: &FrameSender) -> Vec<FrameSender> {
        let mut peers = Vec::new();
        for link in self.links.read().unwrap().iter().rev() {
            let peer = &link.sender;
            if !peer.is_closed()
                && peer.node_id() != issuer.node_id()
                && peer.shares_directory(issuer)
                && !peers
                    .iter()
                    .any(|p: &FrameSender| p.node_id() == peer.node_id())
            {
                peers.push(peer.clone());
            }
        }
        peers
    }

    pub(super) fn directory_connection(
        &self,
        node: &str,
        authority: &FrameSender,
        endpoints: &[String],
    ) -> Option<FrameSender> {
        self.links
            .read()
            .unwrap()
            .iter()
            .rev()
            .find(|link| {
                link.node_id() == node
                    && !link.sender.is_closed()
                    && link.directory_route.as_ref().is_some_and(|r| {
                        r.authority.same_directory_authority(authority)
                            && endpoints.contains(&r.advertised)
                    })
            })
            .map(|l| l.sender.clone())
    }

    pub(super) async fn directory_sender(
        weak: &Weak<Self>,
        node: &str,
        authority: FrameSender,
    ) -> Option<FrameSender> {
        let (ingress, gate, slots, mut shutdown) = {
            let system = weak.upgrade()?;
            if system.is_closing() {
                return None;
            }
            if let Some((endpoints, CacheState::Fresh)) =
                system
                    .ingress
                    .cached_directory_route(&authority, node, Instant::now())
            {
                if let Some(direct) = system.directory_connection(node, &authority, &endpoints) {
                    return Some(system.business_direct(node, direct));
                }
            }
            (
                system.ingress.clone(),
                system.discovery_gate(node),
                system.discovery_slots.clone(),
                system.shutdown_tx.subscribe(),
            )
        };
        let resolution = async {
            let _gate = gate.lock().await;
            let _slot = slots.acquire_owned().await.ok()?;
            let initial = ingress.cached_directory_route(&authority, node, Instant::now());
            // A failed cached endpoint gets one fresh lookup before relay fallback.
            if let Some((endpoints, CacheState::Fresh)) = initial.as_ref() {
                if let Some(peer) =
                    Self::dial_directory_endpoints(weak, node, &authority, endpoints, false).await
                {
                    return Some(peer);
                }
            }
            let lookups = if matches!(initial, Some((_, CacheState::Fresh))) {
                1
            } else {
                2
            };
            for _ in 0..lookups {
                let result = Box::pin(Self::resolve_directory_member(
                    weak, &ingress, node, &authority,
                ))
                .await;
                match result {
                    Some((issuer, true)) => {
                        let (endpoints, _) =
                            ingress.cached_directory_route(&issuer, node, Instant::now())?;
                        if let Some(peer) =
                            Self::dial_directory_endpoints(weak, node, &issuer, &endpoints, false)
                                .await
                        {
                            return Some(peer);
                        }
                    }
                    Some((_, false)) => return None,
                    None => break,
                }
            }
            // Re-read after the await. An INVALIDATE, newer response or eviction
            // can revoke the stale fallback while a query is in flight.
            let issuer = ingress.cached_directory_authority(node)?;
            if !issuer.same_connection(&authority) && !issuer.shares_directory(&authority) {
                return None;
            }
            let (endpoints, state) =
                ingress.cached_directory_route(&issuer, node, Instant::now())?;
            if state != CacheState::Stale {
                return None;
            }
            Self::dial_directory_endpoints(weak, node, &issuer, &endpoints, true).await
        };
        let direct = tokio::select! {
            biased;
            _ = shutdown.wait_for(|closed| *closed) => return None,
            r = tokio::time::timeout(Duration::from_secs(5),resolution) => r.ok().flatten(),
        };
        let system = weak.upgrade()?;
        if system.is_closing() {
            return None;
        }
        if let Some(peer) = direct {
            return Some(system.business_direct(node, peer));
        }
        (system.config.topology.mode == crate::topology::TopologyMode::Hybrid
            && system.config.topology.relay_fallback)
            .then(|| system.relay_sender(node))
            .flatten()
    }

    async fn resolve_directory_member(
        weak: &Weak<Self>,
        ingress: &crate::ingress::Ingress,
        node: &str,
        primary: &FrameSender,
    ) -> Option<(FrameSender, bool)> {
        use futures::{stream::FuturesUnordered, StreamExt};
        let query = |peer: FrameSender| async move {
            let entry = ingress
                .resolve_remote(&peer, node, 0, Duration::from_secs(2))
                .await
                .ok()?;
            Some((peer, entry.is_some()))
        };
        let alternates = weak.upgrade()?.directory_alternates(primary);
        let mut reads = FuturesUnordered::new();
        if !primary.is_closed() {
            if alternates.is_empty() {
                return query(primary.clone()).await;
            }
            // Give a healthy issuer the first read. A live minority can hold
            // it until the two-second ReadIndex deadline; keep that read in
            // flight while other authenticated replicas get a chance to reply.
            reads.push(query(primary.clone()));
            if let Ok(Some(Some(result))) =
                tokio::time::timeout(Duration::from_millis(100), reads.next()).await
            {
                return Some(result);
            }
        }
        reads.extend(alternates.into_iter().map(query));
        while let Some(result) = reads.next().await {
            if result.is_some() {
                return result;
            }
        }
        None
    }

    async fn dial_directory_endpoints(
        weak: &Weak<Self>,
        node: &str,
        authority: &FrameSender,
        endpoints: &[String],
        allow_stale: bool,
    ) -> Option<FrameSender> {
        let (config, transport, ingress) = {
            let system = weak.upgrade()?;
            if system.is_closing() {
                return None;
            }
            if let Some(peer) = system.directory_connection(node, authority, endpoints) {
                return Some(peer);
            }
            (
                system.config.clone(),
                system.transport.clone(),
                system.ingress.clone(),
            )
        };
        for advertised in endpoints {
            let Ok(endpoint) =
                parrot_config::endpoint::SeedEndpoint::parse(advertised, config.scheme)
            else {
                continue;
            };
            if endpoint.scheme != config.scheme
                || (endpoint.identity_is_explicit && endpoint.node_id != node)
            {
                continue;
            }
            let route = if let Some(host) = endpoint.host.as_ref() {
                if let Some(addr) = endpoint.socket_addr() {
                    NodeEndpoint::Address(NodeAddr {
                        node_id: node.into(),
                        identity_is_explicit: true,
                        scheme: config.scheme.into(),
                        addr,
                    })
                } else {
                    NodeEndpoint::Dns {
                        node_id: node.into(),
                        scheme: config.scheme.into(),
                        host: host.clone(),
                        port: endpoint.port,
                    }
                }
            } else {
                NodeEndpoint::Address(NodeAddr::mem(node))
            };
            let Ok(addresses) = discovery::addresses(&route).await else {
                continue;
            };
            for address in addresses {
                if (address.scheme != "mem" && address.addr.ip().is_unspecified())
                    || config.validate_peer_address(&address).is_err()
                {
                    continue;
                }
                let Ok(Ok(conn)) =
                    tokio::time::timeout(Duration::from_secs(1), transport.connect(&address)).await
                else {
                    continue;
                };
                let sender = conn.sender.clone();
                let still_valid = ingress
                    .cached_directory_route(authority, node, Instant::now())
                    .is_some_and(|(rows, state)| {
                        (allow_stale || state == CacheState::Fresh) && rows.contains(advertised)
                    });
                if !still_valid || conn.node_id != node {
                    sender.close();
                    return None;
                }
                let Some(system) = weak.upgrade() else {
                    sender.close();
                    return None;
                };
                system
                    .register_routed_link(
                        conn,
                        None,
                        Some(Endpoint {
                            authority: authority.clone(),
                            advertised: advertised.clone(),
                        }),
                    )
                    .ok()?;
                // An ordered grant may still need its original physical peer
                // to certify retirement. Keep one previous endpoint for this
                // handoff. Business selection checks the advertised set.
                let retired: Vec<_> = system
                    .links
                    .read()
                    .unwrap()
                    .iter()
                    .rev()
                    .filter(|l| {
                        l.node_id() == node
                            && l.directory_route.as_ref().is_some_and(|r| {
                                r.authority.same_directory_authority(authority)
                                    && !endpoints.contains(&r.advertised)
                            })
                    })
                    .skip(1)
                    .map(|l| l.sender.clone())
                    .collect();
                for peer in retired {
                    peer.close();
                }
                return Some(sender);
            }
        }
        None
    }
}
