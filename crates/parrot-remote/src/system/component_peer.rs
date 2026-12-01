// SPDX-License-Identifier: AGPL-3.0-only
use super::{FrameSender, RemoteActorSystem};
use crate::admin_v2::{ComponentDeploy, ComponentStateReport};
use crate::{security::PeerAuthentication, RemoteError};
use std::sync::Arc;

pub(super) enum AdminTarget<'a> {
    Node(&'a str),
    Pinned(&'a ComponentPeer),
}

/// Direct mTLS connection used for one component observation and mutation pass.
pub struct ComponentPeer {
    system: Arc<RemoteActorSystem>,
    node: String,
    pub(super) sender: FrameSender,
}

impl RemoteActorSystem {
    pub fn component_peer(self: &Arc<Self>, node: &str) -> Result<ComponentPeer, RemoteError> {
        let sender = self
            .direct_sender_of(node)
            .ok_or_else(|| RemoteError::UnknownNode(node.into()))?;
        if sender.authentication() != PeerAuthentication::MutualTls {
            return Err(RemoteError::Transport(
                "component reconciliation requires a direct mTLS peer".into(),
            ));
        }
        Ok(ComponentPeer {
            system: self.clone(),
            node: node.into(),
            sender,
        })
    }
}

impl ComponentPeer {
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
}
