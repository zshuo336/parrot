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
        let prior = prior
            .cloned()
            .or_else(|| self.ingress.cached_directory_authority(node));
        links
            .iter()
            .rev()
            .find(|link| {
                link.sender.is_directory_authority()
                    && !link.sender.is_closed()
                    && prior.as_ref().is_none_or(|authority| {
                        authority.node_id() == link.node_id()
                            && authority.authentication() == link.sender.authentication()
                    })
                    && link.node_id() != node
            })
            .map(|l| l.sender.clone())
            .or(prior)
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
                        r.authority.node_id() == authority.node_id()
                            && r.authority.authentication() == authority.authentication()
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
            let cached = || ingress.cached_directory_route(&authority, node, Instant::now());
            let initial = cached();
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
                if authority.is_closed() {
                    break;
                }
                match ingress
                    .resolve_remote(&authority, node, 0, Duration::from_secs(2))
                    .await
                {
                    Ok(Some(_)) => {
                        let (endpoints, _) = cached()?;
                        if let Some(peer) = Self::dial_directory_endpoints(
                            weak, node, &authority, &endpoints, false,
                        )
                        .await
                        {
                            return Some(peer);
                        }
                    }
                    Ok(None) => return None,
                    Err(_) => break,
                }
            }
            // Re-read after the await. An INVALIDATE, newer response or eviction
            // can revoke the stale fallback while a query is in flight.
            let (endpoints, state) = cached()?;
            if state != CacheState::Stale {
                return None;
            }
            Self::dial_directory_endpoints(weak, node, &authority, &endpoints, true).await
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
                                r.authority.node_id() == authority.node_id()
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
