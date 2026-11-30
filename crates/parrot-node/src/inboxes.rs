// SPDX-License-Identifier: AGPL-3.0-only
use crate::{runtime::NodeError, FacadeLookup, NInc};
use bytes::Bytes;
use parrot_remote::{
    durable::{DurableReceiver, InboxLimits, TransactionalInbox},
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
    let inbox = TransactionalInbox::open(
        directory,
        node,
        COUNTER_PATH,
        Bytes::from_static(&[0; 8]),
        InboxLimits::default(),
        |state, message| {
            if message.type_key != "bin:deploy::NInc#v1" {
                return Err("durable counter requires NInc".into());
            }
            let increment =
                parrot_api::message::serde_remote_deserialize::<NInc>(&message.payload)?;
            let total = u64::from_le_bytes(
                state
                    .try_into()
                    .map_err(|_| "invalid durable counter state")?,
            );
            Ok(Bytes::copy_from_slice(
                &total
                    .checked_add(increment.0)
                    .ok_or("durable counter overflow")?
                    .to_le_bytes(),
            ))
        },
    )
    .await?;
    if inbox.handle().snapshot().state.len() != 8 {
        return Err("invalid durable counter state".into());
    }
    Ok(inbox)
}
