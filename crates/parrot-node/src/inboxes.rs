// SPDX-License-Identifier: AGPL-3.0-only
use crate::{runtime::NodeError, FacadeLookup};
use parrot_remote::{
    durable::{DurableReceiver, TransactionalInbox},
    LocalLookup,
};
use std::{collections::HashMap, path::Path, sync::Arc};

pub(crate) struct HostedLookup(HashMap<String, Arc<dyn DurableReceiver>>);

impl HostedLookup {
    pub(crate) fn new(node: &str, inboxes: &[TransactionalInbox]) -> Result<Self, NodeError> {
        let mut routes = HashMap::new();
        for inbox in inboxes {
            let (receiver, path) = inbox.binding();
            if receiver != node || !parrot_config::actor_acl::canonical_actor_path(path) {
                return Err(
                    format!("invalid inbox binding {receiver}{path} for node {node}").into(),
                );
            }
            let handle = inbox.handle();
            if handle.snapshot().closed {
                return Err(format!("inbox {path} is closed").into());
            }
            if routes
                .insert(
                    path.to_owned(),
                    Arc::new(handle) as Arc<dyn DurableReceiver>,
                )
                .is_some()
            {
                return Err(format!("duplicate transactional inbox path {path}").into());
            }
        }
        Ok(Self(routes))
    }
}

#[async_trait::async_trait]
impl LocalLookup for HostedLookup {
    fn mirror_state_view(
        &self,
        address: &parrot_remote::component_instance::ComponentAddress,
    ) -> Option<parrot_api::published_state::StateView> {
        crate::executor_v2::NodeComponentExecutor::node_instance(
            &address.component,
            address.generation,
            &address.path,
        )?
        .published_state()
    }
    fn mirror_path_mailbox_receipt(
        &self,
        path: &str,
        target: &dyn parrot_api::address::ActorRef,
    ) -> Option<parrot_api::types::BoxedFuture<'static, Result<(), String>>> {
        crate::executor_v2::NodeComponentExecutor::path_mailbox_receipt(
            path,
            &Arc::from(target.clone_boxed()),
        )
    }
    fn mirror_mailbox_receipt(
        &self,
        address: &parrot_remote::component_instance::ComponentAddress,
    ) -> Option<parrot_api::types::BoxedFuture<'static, Result<(), String>>> {
        crate::executor_v2::NodeComponentExecutor::mirror_mailbox_receipt(address)
    }
    async fn lookup_wire(
        &self,
        component: &str,
        binding: [u8; 16],
        path: &str,
    ) -> Option<parrot_remote::component_instance::ComponentInstance> {
        match self.lookup_wire_target(component, binding, path).await? {
            parrot_remote::component_instance::WireTarget::Remote(instance) => Some(instance),
            parrot_remote::component_instance::WireTarget::Local { .. } => None,
        }
    }
    async fn lookup_wire_target(
        &self,
        component: &str,
        binding: [u8; 16],
        path: &str,
    ) -> Option<parrot_remote::component_instance::WireTarget> {
        crate::executor_v2::NodeComponentExecutor::node_wire(component, binding, path).await
    }
    async fn lookup_component(
        &self,
        component: &str,
        generation: [u8; 16],
        path: &str,
    ) -> Option<parrot_api::types::BoxedActorRef> {
        crate::executor_v2::NodeComponentExecutor::node_instance(component, generation, path)
    }
    async fn lookup(&self, path: &str) -> Option<parrot_api::types::BoxedActorRef> {
        FacadeLookup.lookup(path).await
    }
    fn durable_receiver(&self, path: &str) -> Option<Arc<dyn DurableReceiver>> {
        self.0.get(path).cloned()
    }
}

pub const COUNTER_PATH: &str = "/user/durable-counter";

/// Packaged transactional endpoint for NInc. State is a little-endian u64.
pub async fn open_counter(directory: &Path, node: &str) -> Result<TransactionalInbox, NodeError> {
    Ok(parrot_app::durable::inbox::COUNTER
        .open(directory, node, COUNTER_PATH)
        .await?)
}
