// SPDX-License-Identifier: AGPL-3.0-only
//! Direct administrative RPCs for a preprovisioned Directory replication group.
use super::{client::DirectoryClient, network::NetworkDirectoryError};
use crate::{raft::VoterConfiguration, NodeAddr};
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub(crate) const KEY: &str = "parrot:directory:membership#v1";
pub(crate) const PATH: &str = "/_directory/membership/v1";
pub(crate) const REPLY: &str = "parrot:directory:membership-result#v1";
const MAX_WIRE: usize = 32 * 1024;

/// Compare both fields before changing membership. Compaction may advance the
/// configuration position. Refresh the observation after a stale request.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MembershipVersion {
    pub term: u64,
    pub index: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MembershipStatus {
    pub version: MembershipVersion,
    pub configuration: Option<VoterConfiguration>,
    pub leader: Option<String>,
    pub is_leader: bool,
    pub applied_index: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum MembershipOperation {
    Observe,
    Begin {
        expected: MembershipVersion,
        voters: Vec<String>,
    },
    Finish {
        expected: MembershipVersion,
    },
}
#[derive(Serialize, Deserialize)]
struct Wire {
    group: String,
    operation: MembershipOperation,
    timeout_ms: u64,
}

pub(super) fn decode(
    bytes: &[u8],
    group: &str,
) -> Result<(MembershipOperation, Duration), NetworkDirectoryError> {
    let wire: Wire = parrot_api::message::serde_remote_deserialize_with_limits(
        bytes,
        parrot_api::message::RemoteDecodeLimits {
            max_payload_bytes: MAX_WIRE,
            max_depth: 10,
            max_values: 64,
        },
    )
    .map_err(NetworkDirectoryError::Invalid)?;
    if wire.group != group {
        return Err(NetworkDirectoryError::Forbidden);
    }
    if !(1..=60_000).contains(&wire.timeout_ms) {
        return Err(NetworkDirectoryError::Invalid(
            "invalid membership deadline".into(),
        ));
    }
    Ok((wire.operation, Duration::from_millis(wire.timeout_ms)))
}
impl DirectoryClient {
    /// Observe is local. Mutations require a fresh leader quorum and a matching
    /// version. The reply reports local durable admission and the applied prefix.
    pub async fn membership(
        &self,
        peer: &NodeAddr,
        operation: MembershipOperation,
        timeout: Duration,
    ) -> Result<MembershipStatus, NetworkDirectoryError> {
        if timeout < Duration::from_millis(1) || timeout > Duration::from_secs(60) {
            return Err(NetworkDirectoryError::Invalid(
                "membership deadline must be 1..60000ms".into(),
            ));
        }
        let deadline = tokio::time::Instant::now() + timeout;
        if let MembershipOperation::Begin { voters, .. } = &operation {
            if voters.is_empty() || voters.len() > 17 || voters.iter().any(|v| v.len() > 1024) {
                return Err(NetworkDirectoryError::Invalid("invalid voter set".into()));
            }
        }
        let wire = Wire {
            group: self.group().into(),
            operation,
            timeout_ms: timeout.as_millis() as u64,
        };
        let bytes = bincode::serde::encode_to_vec(wire, bincode::config::standard())
            .map_err(|e| NetworkDirectoryError::Invalid(e.to_string()))?;
        self.call_wire(peer, bytes, PATH, KEY, REPLY, deadline)
            .await
    }
}
