//! Retry one immutable invocation through a bounded, explicitly trusted route set.
use super::{
    current_operation, deadline, encode, NetworkDirectoryError, Operation, OwnershipClient,
    OwnershipCommand, OwnershipStatus, View,
};
use crate::{NodeAddr, RemoteActorSystem};
use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::time::Instant;

/// Fixed authenticated Directory routes, with bounded failover and no mutation
/// of request identity. This is not a membership or quorum implementation.
///
/// Successful historical retries retain their original outcome; use a fresh
/// observation to learn current ownership. Cancellation/timeout does not undo
/// committed work. All routes must belong to the same persistent group.
#[derive(Clone)]
pub struct OwnershipClusterClient {
    direct: OwnershipClient,
    peers: Arc<[NodeAddr]>,
    preferred: Arc<AtomicUsize>,
    attempt_timeout: Duration,
    shutdown: tokio::sync::watch::Receiver<bool>,
}

impl OwnershipClusterClient {
    /// One to 64 explicit routes, including alternate addresses for a member.
    /// Duplicate routes, invalid identities and mixed transports are rejected.
    /// Routes and authentication remain operator controlled; hints never add
    /// destinations. This does not change the group's voting configuration.
    pub fn new(
        remote: Arc<RemoteActorSystem>,
        group: impl Into<String>,
        peers: Vec<NodeAddr>,
    ) -> Result<Self, NetworkDirectoryError> {
        let mut distinct = HashSet::new();
        if peers.is_empty()
            || peers.len() > 64
            || peers.iter().any(|peer| {
                !peer.identity_is_explicit
                    || peer.scheme != remote.config.scheme
                    || parrot_config::endpoint::validate_node_id(&peer.node_id).is_err()
                    || !distinct.insert(peer.clone())
            })
        {
            return Err(NetworkDirectoryError::Invalid(
                "invalid ownership routes".into(),
            ));
        }
        Ok(Self {
            shutdown: remote.shutdown_signal(),
            direct: OwnershipClient::new(remote, group)?,
            peers: peers.into(),
            preferred: Arc::new(AtomicUsize::new(0)),
            attempt_timeout: Duration::from_millis(500),
        })
    }

    /// Set the per-route budget for the deployment's expected latency. The
    /// default is 500ms; (0,60s] is accepted and the total deadline still wins.
    pub fn with_attempt_timeout(
        mut self,
        timeout: Duration,
    ) -> Result<Self, NetworkDirectoryError> {
        if timeout.is_zero() || timeout > Duration::from_secs(60) {
            return Err(NetworkDirectoryError::Invalid(
                "invalid ownership attempt timeout".into(),
            ));
        }
        self.attempt_timeout = timeout;
        Ok(self)
    }

    /// One total deadline includes every connection, submission and backoff.
    /// A stalled member gets the configured per-attempt budget (default 500ms).
    /// Pending and transient failures rotate through the fixed
    /// routes, always submitting exactly the original client/ID/command bytes.
    /// Invalid, forbidden and capacity errors return immediately.
    pub async fn submit_and_wait(
        &self,
        id: &str,
        command: &OwnershipCommand,
        timeout: Duration,
    ) -> Result<OwnershipStatus, NetworkDirectoryError> {
        let end = deadline(timeout)?;
        encode(&self.direct.client, id, command)
            .map_err(|e| NetworkDirectoryError::Invalid(e.to_string()))?;
        self.retry(
            Operation::Submit {
                id: id.into(),
                command: command.clone(),
            },
            end,
        )
        .await
    }
    /// Retry the host's immutable claim or release. Its receipt remains
    /// available while the resulting generation is current. A superseded
    /// invocation returns Retired, including when another host owns the resource.
    pub async fn submit_shard_control(
        &self,
        id: &str,
        command: &OwnershipCommand,
        timeout: Duration,
    ) -> Result<OwnershipStatus, NetworkDirectoryError> {
        let end = deadline(timeout)?;
        super::control::encode(&self.direct.client, id, command, false)
            .map_err(|e| NetworkDirectoryError::Invalid(e.to_string()))?;
        self.retry(
            Operation::ShardControl {
                id: id.into(),
                command: command.clone(),
                timeout_ms: timeout.min(self.attempt_timeout).as_millis().max(1) as u64,
            },
            end,
        )
        .await
    }
    /// Compare-and-swap a currently held generation. Callers must install an
    /// external receiver fence before starting work under the new generation.
    pub async fn replace_shard_holder(
        &self,
        id: &str,
        resource: &str,
        expected: u64,
        timeout: Duration,
    ) -> Result<OwnershipStatus, NetworkDirectoryError> {
        let end = deadline(timeout)?;
        super::control::encode(
            &self.direct.client,
            id,
            &OwnershipCommand::Claim {
                resource: resource.into(),
                expected: Some(expected),
            },
            true,
        )
        .map_err(|e| NetworkDirectoryError::Invalid(e.to_string()))?;
        self.retry(
            Operation::ReplaceShardHolder {
                id: id.into(),
                resource: resource.into(),
                expected,
                timeout_ms: timeout.min(self.attempt_timeout).as_millis().max(1) as u64,
            },
            end,
        )
        .await
    }
    /// Retry an immutable state write in the client's numbered window for this resource.
    /// Retain the original window, ID and command until the application acknowledges it.
    pub async fn write_in_window(
        &self,
        window: u64,
        id: &str,
        command: &OwnershipCommand,
        timeout: Duration,
    ) -> Result<OwnershipStatus, NetworkDirectoryError> {
        let end = deadline(timeout)?;
        super::window::encode(&self.direct.client, window, id, command)
            .map_err(|e| NetworkDirectoryError::Invalid(e.to_string()))?;
        self.retry(
            Operation::WindowWrite {
                window,
                id: id.into(),
                command: command.clone(),
                timeout_ms: timeout.min(self.attempt_timeout).as_millis().max(1) as u64,
            },
            end,
        )
        .await
    }
    /// Seal all windows through this number for this authenticated client and resource.
    /// Late writes in a sealed window, including unseen IDs, return Retired.
    pub async fn retire_write_windows(
        &self,
        resource: &str,
        through: u64,
        timeout: Duration,
    ) -> Result<OwnershipStatus, NetworkDirectoryError> {
        let end = deadline(timeout)?;
        super::validate_resource(resource)
            .map_err(|e| NetworkDirectoryError::Invalid(e.to_string()))?;
        self.retry(
            Operation::RetireWriteWindows {
                resource: resource.into(),
                through,
            },
            end,
        )
        .await
    }
    async fn retry(
        &self,
        operation: Operation,
        end: Instant,
    ) -> Result<OwnershipStatus, NetworkDirectoryError> {
        let payload = self.direct.encode_wire(operation)?;
        let mut index = self.preferred.load(Ordering::Relaxed);
        let retry = tokio::time::timeout_at(end, async {
            loop {
                let now = Instant::now();
                if now >= end {
                    return Err(NetworkDirectoryError::Timeout);
                }
                let attempt = end.min(now + self.attempt_timeout);
                match self
                    .direct
                    .send_wire(&self.peers[index], payload.clone(), attempt)
                    .await
                {
                    Ok(status) if status.terminal() => {
                        self.preferred.store(index, Ordering::Relaxed);
                        return Ok(status);
                    }
                    Err(
                        error @ (NetworkDirectoryError::Invalid(_)
                        | NetworkDirectoryError::Forbidden
                        | NetworkDirectoryError::Capacity),
                    ) => return Err(error),
                    Ok(_) | Err(_) => {}
                }
                index = (index + 1) % self.peers.len();
                tokio::time::sleep_until(end.min(Instant::now() + Duration::from_millis(20))).await;
            }
        });
        let mut shutdown = self.shutdown.clone();
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|closed| *closed) => Err(NetworkDirectoryError::Closed),
            result = retry => result.map_err(|_| NetworkDirectoryError::Timeout)?,
        }
    }

    /// Obtain a fresh leader/quorum observation through the configured routes.
    pub async fn observe(
        &self,
        resource: &str,
        timeout: Duration,
    ) -> Result<OwnershipStatus, NetworkDirectoryError> {
        self.current(resource, View::Owner, timeout).await
    }

    /// Return coherent ownership and state at the successful read attempt.
    pub async fn read_value(
        &self,
        resource: &str,
        timeout: Duration,
    ) -> Result<OwnershipStatus, NetworkDirectoryError> {
        self.current(resource, View::Value, timeout).await
    }
    async fn current(
        &self,
        resource: &str,
        view: View,
        timeout: Duration,
    ) -> Result<OwnershipStatus, NetworkDirectoryError> {
        let end = deadline(timeout)?;
        self.retry(
            current_operation(resource, view, timeout.min(self.attempt_timeout))?,
            end,
        )
        .await
    }
}
