// SPDX-License-Identifier: AGPL-3.0-only
//! Direct business delivery to one observed Node deployment.
use crate::{ref_::RemoteActorRef, RemoteError};
use parrot_api::{
    address::ActorRef,
    types::{ActorResult, BoxedFuture, BoxedMessage},
};
use std::time::Duration;
mod drain;
pub(crate) use drain::WireCall;
pub use drain::WireDrain;

pub(crate) const KEY: &str = "bin:parrot.component.InstanceMessage#v1";

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct InstanceMessage<'a> {
    pub generation: [u8; 16],
    pub component: &'a str,
    pub key: &'a str,
    pub payload: &'a [u8],
}

impl<'a> InstanceMessage<'a> {
    pub fn decode(bytes: &'a [u8]) -> Result<Self, &'static str> {
        let (message, read): (Self, _) =
            bincode::serde::borrow_decode_from_slice(bytes, bincode::config::standard())
                .map_err(|_| "invalid instance message")?;
        if read != bytes.len()
            || message.component.is_empty()
            || message.component.len() > 1024
            || message.key.is_empty()
            || message.key == KEY
        {
            return Err("invalid instance message fields");
        }
        Ok(message)
    }
}

/// Identifies an instance across controllers and nodes. Possession conveys no
/// network privileges. The receiver checks its actor ACL against the actual path.
#[derive(Debug, Clone, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ComponentAddress {
    pub node: String,
    pub component: String,
    pub generation: [u8; 16],
    pub path: String,
}

/// Operator request to install one alias on the node that owns the source.
/// Both endpoints must identify concrete, previously resolved instances.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ComponentWire {
    pub source: ComponentAddress,
    pub alias: String,
    pub target: ComponentAddress,
}

/// Complete manifest-owned alias set for a particular source instance.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ComponentWiring {
    pub source: ComponentAddress,
    pub aliases: std::collections::BTreeMap<String, ComponentAddress>,
}

impl ComponentAddress {
    /// Follow the current manifest-managed target of this alias for the life
    /// of the specified source deployment. Existing in-flight calls keep
    /// their selected binding. Source replacement invalidates the entry.
    pub fn managed_entrypoint(&self, source_generation: [u8; 16]) -> Result<Self, RemoteError> {
        if !self
            .path
            .strip_prefix("/wiring/")
            .and_then(|suffix| suffix.split_once('/'))
            .is_some_and(|(name, alias)| name == self.component && !alias.is_empty())
        {
            return Err(RemoteError::Transport(
                "expected a component wiring address".into(),
            ));
        }
        Ok(Self {
            generation: source_generation,
            ..self.clone()
        })
    }
    /// Management selector for a whole source deployment, outside the business namespace.
    pub fn wiring_source_path(component: &str) -> String {
        format!("/_wiring/source/{component}")
    }
    pub fn connect(
        &self,
        remote: &std::sync::Arc<crate::RemoteActorSystem>,
    ) -> Result<ComponentInstance, RemoteError> {
        remote.component_peer(&self.node)?.connect_instance(self)
    }
}

/// Message-only reference. The physical connection and deployment generation
/// are fixed at construction. A failed or timed-out send is never retried.
#[derive(Clone)]
pub struct ComponentInstance(pub(crate) RemoteActorRef);

/// Destination selected by the owner of a generation-bound source alias.
pub enum WireTarget {
    Remote(ComponentInstance),
    Local {
        actor: parrot_api::types::BoxedActorRef,
        source: WireDrain,
    },
}
impl ComponentInstance {
    /// Attach the forwarding source's retirement barrier to this outbound handle.
    pub fn with_source_drain(mut self, drain: WireDrain) -> Self {
        self.0.source_drain = Some(drain);
        self
    }
    pub fn same_connection(&self, other: &Self) -> bool {
        self.0.same_component_connection(&other.0)
    }
    pub fn ask(
        &self,
        message: BoxedMessage,
        timeout: Duration,
    ) -> BoxedFuture<'_, ActorResult<BoxedMessage>> {
        self.0.send_with_timeout(message, Some(timeout))
    }
    pub fn tell(
        &self,
        message: BoxedMessage,
        timeout: Duration,
    ) -> BoxedFuture<'_, ActorResult<()>> {
        Box::pin(self.0.deliver_with_ack(message, timeout))
    }
}
