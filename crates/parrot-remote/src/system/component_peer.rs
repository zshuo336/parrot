// SPDX-License-Identifier: AGPL-3.0-only
use super::{FrameSender, RemoteActorSystem};
use crate::admin_v2::{
    v2_err, AdminCommandV2, AdminReplyV2, ComponentDeploy, ComponentStateReport,
};
use crate::{security::PeerAuthentication, RemoteError};
use std::sync::Arc;

pub(super) enum AdminTarget<'a> {
    Node(&'a str),
    Direct(&'a str),
    Pinned(&'a ComponentPeer),
}

/// Direct mTLS connection used for one component observation and mutation pass.
pub struct ComponentPeer {
    system: Arc<RemoteActorSystem>,
    node: String,
    pub(super) sender: FrameSender,
}

/// An exact generation observed on this physical connection.
pub struct ComponentRetirement<'a> {
    peer: &'a ComponentPeer,
    name: String,
    generation: [u8; 16],
    remaining: u32,
}

impl ComponentRetirement<'_> {
    pub fn generation(&self) -> [u8; 16] {
        self.generation
    }
    /// Check that the full cohort associated with this receipt is still owned.
    pub async fn confirm(&self, expected: ComponentDeploy) -> Result<(), RemoteError> {
        if expected.name != self.name
            || self.peer.inspect_generation(expected).await?
                != Some((self.generation, self.remaining))
        {
            return Err(RemoteError::Transport(format!(
                "component {} changed after creation",
                self.name
            )));
        }
        Ok(())
    }

    pub async fn forwarding_barrier(
        &self,
        phase: crate::admin_v2::ForwardingBarrier,
        timeout: std::time::Duration,
    ) -> Result<(), RemoteError> {
        let cmd = AdminCommandV2::PrepareComponentRetirement {
            req_id: 0,
            name: self.name.clone(),
            generation: self.generation,
            phase,
            timeout_ms: timeout.as_millis().min(60_000) as u64,
        };
        match self
            .peer
            .system
            .admin_roundtrip_at(AdminTarget::Pinned(self.peer), cmd)
            .await?
        {
            AdminReplyV2::ComponentGeneration {
                generation,
                remaining,
                ..
            } if generation == self.generation && remaining == self.remaining => Ok(()),
            AdminReplyV2::Failed { code, detail, .. } => Err(RemoteError::AdminRejected {
                operation: "retirement-barrier",
                code,
                detail,
            }),
            _ => Err(RemoteError::Transport(
                "retirement barrier did not confirm the observed cohort".into(),
            )),
        }
    }
    pub async fn retire(&self, timeout: std::time::Duration) -> Result<u32, RemoteError> {
        let cmd = AdminCommandV2::RetireComponent {
            req_id: 0,
            name: self.name.clone(),
            generation: self.generation,
            timeout_ms: timeout.as_millis().min(60_000) as u64,
        };
        match self
            .peer
            .system
            .admin_roundtrip_at(AdminTarget::Pinned(self.peer), cmd)
            .await?
        {
            AdminReplyV2::Drained {
                drained,
                aborted: 0,
                ..
            } if drained == self.remaining as usize => Ok(self.remaining),
            AdminReplyV2::Drained {
                drained, aborted, ..
            } => Err(RemoteError::Transport(format!(
                "incomplete retirement: expected {}, drained {drained}, aborted {aborted}",
                self.remaining
            ))),
            AdminReplyV2::Failed { code, detail, .. } => Err(RemoteError::AdminRejected {
                operation: "retire",
                code,
                detail,
            }),
            _ => Err(RemoteError::Transport("unexpected retirement reply".into())),
        }
    }
}

impl RemoteActorSystem {
    pub fn component_peer(self: &Arc<Self>, node: &str) -> Result<ComponentPeer, RemoteError> {
        let peer = self.direct_peer(node)?;
        if peer.sender.authentication() != PeerAuthentication::MutualTls {
            return Err(RemoteError::Transport(
                "component reconciliation requires a direct mTLS peer".into(),
            ));
        }
        Ok(peer)
    }
    pub(super) fn direct_peer(self: &Arc<Self>, node: &str) -> Result<ComponentPeer, RemoteError> {
        let sender = self
            .direct_sender_of(node)
            .ok_or_else(|| RemoteError::UnknownNode(node.into()))?;
        Ok(ComponentPeer {
            system: self.clone(),
            node: node.into(),
            sender,
        })
    }
}

impl ComponentPeer {
    pub(crate) fn connect_shadow(
        &self,
        address: &crate::component_instance::ComponentAddress,
    ) -> Result<crate::RemoteActorRef, RemoteError> {
        if !self.sender.instance_shadow || !self.sender.supports_mirror_shadow() {
            return Err(RemoteError::Transport(
                "peer does not support generation-bound mirrors".into(),
            ));
        }
        Ok(self.connect_instance(address)?.0)
    }
    pub(crate) fn receipt_sender(&self) -> Option<&FrameSender> {
        self.sender.component_receipts.then_some(&self.sender)
    }
    /// Check or replace a node's managed wiring sets in one operation. Receipts
    /// use manifest-qualified aliases; validation does not issue addresses.
    pub async fn reconcile_node_wiring(
        &self,
        sources: &[crate::component_instance::ComponentWiring],
        validate_only: bool,
    ) -> Result<
        std::collections::BTreeMap<String, crate::component_instance::ComponentAddress>,
        RemoteError,
    > {
        if sources.is_empty() || sources.iter().any(|w| w.source.node != self.node) {
            return Err(RemoteError::Transport(
                "wiring group requires sources on this node".into(),
            ));
        }
        self.wiring_group_roundtrip(
            sources,
            validate_only,
            AdminCommandV2::ReconcileNodeWiring {
                req_id: 0,
                sources: sources.to_vec(),
                validate_only,
            },
        )
        .await
    }
    /// Hold the group's managed entrypoints or commit and release the exact held group.
    pub async fn activate_node_wiring(
        &self,
        sources: &[crate::component_instance::ComponentWiring],
        decision: [u8; 16],
        phase: crate::admin_v2::WiringPhase,
    ) -> Result<
        std::collections::BTreeMap<String, crate::component_instance::ComponentAddress>,
        RemoteError,
    > {
        self.activate_node_wiring_with_fence(sources, decision, phase, None)
            .await
    }
    /// Apply a journal decision under the indicated Directory acquisition, if elected.
    pub async fn activate_node_wiring_with_fence(
        &self,
        sources: &[crate::component_instance::ComponentWiring],
        decision: [u8; 16],
        phase: crate::admin_v2::WiringPhase,
        fence: Option<crate::admin_v2::WiringFence>,
    ) -> Result<
        std::collections::BTreeMap<String, crate::component_instance::ComponentAddress>,
        RemoteError,
    > {
        let command = match fence {
            Some(fence) => AdminCommandV2::ActivateElectedNodeWiring {
                req_id: 0,
                sources: sources.to_vec(),
                decision,
                phase,
                fence,
            },
            None => AdminCommandV2::ActivateNodeWiring {
                req_id: 0,
                sources: sources.to_vec(),
                decision,
                phase,
            },
        };
        self.wiring_group_roundtrip(
            sources,
            phase != crate::admin_v2::WiringPhase::Publish,
            command,
        )
        .await
    }
    pub async fn request_wiring_permit(
        &self,
        fence: crate::admin_v2::WiringFence,
    ) -> Result<crate::admin_v2::WiringPermit, RemoteError> {
        let command = AdminCommandV2::RequestWiringPermit { req_id: 0, fence };
        match self
            .system
            .admin_roundtrip_at(AdminTarget::Pinned(self), command)
            .await?
        {
            AdminReplyV2::WiringPermitIssued { permit, .. } if permit.fence == fence => Ok(permit),
            AdminReplyV2::Failed { code, detail, .. } => Err(RemoteError::AdminRejected {
                operation: "request-wiring-permit",
                code,
                detail,
            }),
            _ => Err(RemoteError::Transport(
                "unexpected wiring permit reply".into(),
            )),
        }
    }

    pub async fn activate_node_wiring_with_permit(
        &self,
        sources: &[crate::component_instance::ComponentWiring],
        decision: [u8; 16],
        phase: crate::admin_v2::WiringPhase,
        permit: Option<crate::admin_v2::WiringPermit>,
    ) -> Result<
        std::collections::BTreeMap<String, crate::component_instance::ComponentAddress>,
        RemoteError,
    > {
        let Some(permit) = permit else {
            return self.activate_node_wiring(sources, decision, phase).await;
        };
        self.wiring_group_roundtrip(
            sources,
            phase != crate::admin_v2::WiringPhase::Publish,
            AdminCommandV2::ActivatePermittedNodeWiring {
                req_id: 0,
                sources: sources.to_vec(),
                decision,
                phase,
                permit,
            },
        )
        .await
    }
    async fn wiring_group_roundtrip(
        &self,
        sources: &[crate::component_instance::ComponentWiring],
        empty_receipt: bool,
        command: AdminCommandV2,
    ) -> Result<
        std::collections::BTreeMap<String, crate::component_instance::ComponentAddress>,
        RemoteError,
    > {
        let reply = self
            .system
            .admin_roundtrip_at(AdminTarget::Pinned(self), command)
            .await?;
        match reply {
            AdminReplyV2::WiringReconciled { addresses, .. } => {
                let valid = if empty_receipt {
                    addresses.is_empty()
                } else {
                    addresses.len() == sources.iter().map(|w| w.aliases.len()).sum::<usize>()
                        && sources.iter().all(|w| {
                            w.aliases.keys().all(|alias| {
                                let component = &w.source.component;
                                addresses
                                    .get(&format!("{component}:{alias}"))
                                    .is_some_and(|a| self.matches_alias(a, component, alias))
                            })
                        })
                };
                if valid {
                    Ok(addresses)
                } else {
                    Err(RemoteError::Transport("invalid node wiring receipt".into()))
                }
            }
            AdminReplyV2::Failed { code, detail, .. } => Err(RemoteError::AdminRejected {
                operation: "reconcile-node-wiring",
                code,
                detail,
            }),
            _ => Err(RemoteError::Transport(
                "unexpected node wiring receipt".into(),
            )),
        }
    }

    fn matches_alias(
        &self,
        address: &crate::component_instance::ComponentAddress,
        component: &str,
        alias: &str,
    ) -> bool {
        address.node == self.node
            && address.component == component
            && alias
                .strip_prefix("/user/")
                .is_some_and(|tail| address.path == format!("/wiring/{component}/{tail}"))
    }

    pub async fn reconcile_wiring(
        &self,
        wiring: crate::component_instance::ComponentWiring,
    ) -> Result<
        std::collections::BTreeMap<String, crate::component_instance::ComponentAddress>,
        RemoteError,
    > {
        if wiring.source.node != self.node {
            return Err(RemoteError::Transport(
                "wiring requires the source node".into(),
            ));
        }
        let component = wiring.source.component.clone();
        let expected: Vec<_> = wiring.aliases.keys().cloned().collect();
        match self
            .system
            .admin_roundtrip_at(
                AdminTarget::Pinned(self),
                AdminCommandV2::ReconcileComponentWiring {
                    req_id: 0,
                    wiring: Box::new(wiring),
                },
            )
            .await?
        {
            AdminReplyV2::WiringReconciled { addresses, .. }
                if addresses.len() == expected.len()
                    && expected.iter().all(|alias| {
                        addresses
                            .get(alias)
                            .is_some_and(|address| self.matches_alias(address, &component, alias))
                    }) =>
            {
                Ok(addresses)
            }
            AdminReplyV2::Failed { code, detail, .. } => Err(RemoteError::AdminRejected {
                operation: "reconcile-wiring",
                code,
                detail,
            }),
            _ => Err(RemoteError::Transport(
                "unexpected component wiring receipt".into(),
            )),
        }
    }
    /// Install a component-qualified alias on its source and return the
    /// business address. A replacement target or physical link fences the
    /// previous binding. Repeating the same installation is idempotent.
    pub async fn bind_wire(
        &self,
        wire: crate::component_instance::ComponentWire,
    ) -> Result<crate::component_instance::ComponentAddress, RemoteError> {
        if wire.source.node != self.node {
            return Err(RemoteError::Transport(
                "binding requires the source node".into(),
            ));
        }
        let path = wire
            .alias
            .strip_prefix("/user/")
            .map(|suffix| format!("/wiring/{}/{suffix}", wire.source.component))
            .ok_or_else(|| RemoteError::Transport("invalid component alias".into()))?;
        let component = wire.source.component.clone();
        match self
            .system
            .admin_roundtrip_at(
                AdminTarget::Pinned(self),
                AdminCommandV2::BindComponentWire {
                    req_id: 0,
                    wire: Box::new(wire),
                },
            )
            .await?
        {
            AdminReplyV2::WireBound { address, .. }
                if address.node == self.node
                    && address.component == component
                    && address.path == path =>
            {
                Ok(address)
            }
            AdminReplyV2::Failed { code, detail, .. } => Err(RemoteError::AdminRejected {
                operation: "bind-wire",
                code,
                detail,
            }),
            _ => Err(RemoteError::Transport(
                "unexpected wire binding reply".into(),
            )),
        }
    }
    /// Compare the desired deployment and resolve an owned instance or managed
    /// wiring entry. A managed entry follows target switches under the same
    /// source generation. Older Nodes return COMPONENT_NOT_FOUND for entries.
    pub async fn resolve_instance(
        &self,
        expected: ComponentDeploy,
        path: &str,
    ) -> Result<crate::component_instance::ComponentAddress, RemoteError> {
        self.resolve_address(expected, path, None).await
    }

    pub async fn resolve_wire_target(
        &self,
        expected: ComponentDeploy,
        path: &str,
        source_node: &str,
    ) -> Result<crate::component_instance::ComponentAddress, RemoteError> {
        self.resolve_address(expected, path, Some(source_node))
            .await
    }
    async fn resolve_address(
        &self,
        expected: ComponentDeploy,
        path: &str,
        source: Option<&str>,
    ) -> Result<crate::component_instance::ComponentAddress, RemoteError> {
        let name = expected.name.clone();
        let command = if let Some(source) = source {
            AdminCommandV2::ResolveWireTarget {
                req_id: 0,
                expected,
                path: path.into(),
                source_node: source.into(),
            }
        } else {
            AdminCommandV2::ResolveComponentInstance {
                req_id: 0,
                expected,
                path: path.into(),
            }
        };
        let generation = match self
            .system
            .admin_roundtrip_at(AdminTarget::Pinned(self), command)
            .await?
        {
            AdminReplyV2::InstanceResolved { generation, .. } => generation,
            AdminReplyV2::Failed { code, detail, .. } => {
                return Err(RemoteError::AdminRejected {
                    operation: "resolve-instance",
                    code,
                    detail,
                })
            }
            _ => {
                return Err(RemoteError::Transport(
                    "unexpected instance resolution reply".into(),
                ))
            }
        };
        Ok(crate::component_instance::ComponentAddress {
            node: self.node.clone(),
            component: name,
            generation,
            path: path.into(),
        })
    }

    pub(crate) fn connect_instance(
        &self,
        address: &crate::component_instance::ComponentAddress,
    ) -> Result<crate::component_instance::ComponentInstance, RemoteError> {
        self.check_connection()?;
        if !(address.path.starts_with("/user/") || address.path.starts_with("/wiring/"))
            || address.component.is_empty()
            || address.component.len() > 1024
        {
            return Err(RemoteError::Transport("invalid component address".into()));
        }
        let path = crate::actor_path::qualify(&self.node, &address.path)
            .ok_or_else(|| RemoteError::Transport("invalid component instance path".into()))?;
        let inner = crate::RemoteInner {
            system: None,
            nodes: vec![(self.node.clone(), self.sender.clone(), Arc::default())],
            callbacks: self.system.callbacks.clone(),
            self_node: self.system.config.node_id.clone(),
            uplink: None,
            seq_counters: self.system.seq_counters.clone(),
        };
        let mut actor = crate::RemoteActorRef::new(path, &self.node, Arc::new(inner));
        actor.component = Some(Arc::new(address.clone()));
        actor.component_system = Arc::downgrade(&self.system);
        Ok(crate::component_instance::ComponentInstance(actor))
    }
    /// A missing exact component is idempotent absence. Any spec mismatch, timeout
    /// or unsupported executor fails preflight. Never fall back to a path drain.
    pub async fn prepare_retirement(
        &self,
        expected: ComponentDeploy,
    ) -> Result<Option<ComponentRetirement<'_>>, RemoteError> {
        let name = expected.name.clone();
        Ok(self
            .inspect_generation(expected)
            .await?
            .map(|(generation, remaining)| ComponentRetirement {
                peer: self,
                name,
                generation,
                remaining,
            }))
    }

    /// Resolve the owner of a manifest alias. Pool and shard source aliases
    /// belong to the deployment generation, even when one member later retires.
    pub async fn resolve_wiring_source(
        &self,
        expected: ComponentDeploy,
    ) -> Result<crate::component_instance::ComponentAddress, RemoteError> {
        let component = expected.name.clone();
        if matches!(
            expected.instances,
            crate::admin_v2::AdminInstancePolicy::Singleton
        ) {
            return self
                .resolve_instance(expected, &format!("/user/{component}"))
                .await;
        }
        let count = expected.instances.instance_count();
        let Some((generation, remaining)) = self.inspect_generation(expected).await? else {
            return Err(RemoteError::Transport(format!(
                "source component {component} absent"
            )));
        };
        if remaining as usize != count {
            return Err(RemoteError::Transport(format!(
                "source component {component} is incomplete"
            )));
        }
        Ok(crate::component_instance::ComponentAddress {
            node: self.node.clone(),
            path: crate::component_instance::ComponentAddress::wiring_source_path(&component),
            component,
            generation,
        })
    }

    async fn inspect_generation(
        &self,
        expected: ComponentDeploy,
    ) -> Result<Option<([u8; 16], u32)>, RemoteError> {
        let count = expected.instances.instance_count();
        let cmd = AdminCommandV2::InspectComponent {
            req_id: 0,
            expected,
        };
        match self
            .system
            .admin_roundtrip_at(AdminTarget::Pinned(self), cmd)
            .await?
        {
            AdminReplyV2::ComponentGeneration {
                generation,
                remaining,
                ..
            } if remaining > 0 && remaining as usize <= count => Ok(Some((generation, remaining))),
            AdminReplyV2::Failed {
                code: v2_err::COMPONENT_NOT_FOUND,
                ..
            } => Ok(None),
            AdminReplyV2::Failed { code, detail, .. } => Err(RemoteError::AdminRejected {
                operation: "inspect",
                code,
                detail,
            }),
            _ => Err(RemoteError::Transport(
                "unexpected component generation reply".into(),
            )),
        }
    }
    pub fn check_connection(&self) -> Result<(), RemoteError> {
        if self
            .system
            .direct_sender_of(&self.node)
            .is_some_and(|s| s.same_connection(&self.sender))
        {
            Ok(())
        } else {
            Err(RemoteError::UnknownNode(self.node.clone()))
        }
    }

    pub async fn status(&self, selector: &str) -> Result<Vec<ComponentStateReport>, RemoteError> {
        self.system
            .component_status_at(AdminTarget::Pinned(self), selector)
            .await
    }

    pub async fn deploy(&self, component: ComponentDeploy) -> Result<Vec<String>, RemoteError> {
        self.system
            .deploy_component_at(AdminTarget::Pinned(self), component)
            .await
    }

    /// Create a candidate on this peer, refusing to adopt any existing cohort.
    pub async fn stage(
        &self,
        component: ComponentDeploy,
    ) -> Result<ComponentRetirement<'_>, RemoteError> {
        self.stage_with_attempt(component, None).await
    }
    /// Replay an outstanding creation or inspect a completed operation. An
    /// existing candidate must belong to the same attempt and specification.
    pub async fn stage_with_attempt(
        &self,
        component: ComponentDeploy,
        attempt: Option<([u8; 16], bool)>,
    ) -> Result<ComponentRetirement<'_>, RemoteError> {
        let name = component.name.clone();
        let count = component.instances.instance_count();
        let cmd = match attempt {
            Some((attempt, inspect_only)) => AdminCommandV2::StageAttempt {
                req_id: 0,
                component,
                attempt,
                inspect_only,
            },
            None => AdminCommandV2::StageComponent {
                req_id: 0,
                component,
            },
        };
        match self
            .system
            .admin_roundtrip_at(AdminTarget::Pinned(self), cmd)
            .await?
        {
            AdminReplyV2::ComponentGeneration {
                generation,
                remaining,
                ..
            } if remaining as usize == count && remaining > 0 => Ok(ComponentRetirement {
                peer: self,
                name,
                generation,
                remaining,
            }),
            AdminReplyV2::Failed { code, detail, .. } => Err(RemoteError::AdminRejected {
                operation: "stage",
                code,
                detail,
            }),
            _ => Err(RemoteError::Transport(
                "unexpected candidate deployment receipt".into(),
            )),
        }
    }
}
