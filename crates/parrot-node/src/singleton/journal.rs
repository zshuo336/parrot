// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::message::{
    serde_remote_deserialize_with_limits, serde_remote_serialize, RemoteDecodeLimits,
};
use parrot_remote::roles::directory::ownership::{OwnershipRejection, MAX_VALUE_BYTES};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::time::Instant;

const FORMAT: &[u8] = b"PRSC\x01";

#[derive(Serialize, Deserialize)]
struct Receipt {
    window: u64,
    id: String,
    input: [u8; 32],
    reply: Vec<u8>,
}

/// A singleton's application value and durable command receipts share one
/// fenced Directory write. Use one storage format consistently for a resource.
#[derive(Default, Serialize, Deserialize)]
pub struct SingletonCommandState {
    // Fixed length so advancing the retirement floor always fits a full register.
    through: [u8; 8],
    state: Vec<u8>,
    receipts: Vec<Receipt>,
}
impl SingletonCommandState {
    /// Encode an operator-confirmed baseline for a fenced compare-and-swap
    /// migration. Quiesce raw writers and settle outstanding commands first:
    /// their replies cannot be reconstructed from the application value.
    pub fn encode_baseline(state: &[u8], retired_through: u64) -> ActorResult<Vec<u8>> {
        if state.len() > MAX_VALUE_BYTES {
            return Err(error("singleton command state capacity exhausted"));
        }
        Self {
            state: state.to_vec(),
            through: retired_through.to_be_bytes(),
            receipts: Vec::new(),
        }
        .encode()
    }

    /// Inspect a committed Directory value. Uninitialized resources start empty.
    pub fn from_value(value: Option<&OwnershipValue>) -> ActorResult<Self> {
        let Some(value) = value else {
            return Ok(Self::default());
        };
        let payload = value
            .value
            .strip_prefix(FORMAT)
            .ok_or_else(|| error("unrecognized singleton command state"))?;
        let state: Self = serde_remote_deserialize_with_limits(
            payload,
            RemoteDecodeLimits {
                max_payload_bytes: MAX_VALUE_BYTES - FORMAT.len(),
                max_values: MAX_VALUE_BYTES * 2,
                max_depth: 8,
            },
        )
        .map_err(error)?;
        let floor = u64::from_be_bytes(state.through);
        let mut seen = std::collections::HashSet::new();
        for r in &state.receipts {
            validate_id(r.window, &r.id)?;
            if r.window <= floor || !seen.insert((r.window, &r.id)) {
                return Err(error("invalid singleton command receipt"));
            }
        }
        Ok(state)
    }

    pub fn value(&self) -> &[u8] {
        &self.state
    }

    fn encode(&self) -> ActorResult<Vec<u8>> {
        let mut bytes = FORMAT.to_vec();
        bytes.extend(serde_remote_serialize(self).map_err(error)?);
        if bytes.len() > MAX_VALUE_BYTES {
            return Err(error("singleton command state capacity exhausted"));
        }
        Ok(bytes)
    }
}

fn validate_id(window: u64, id: &str) -> ActorResult<()> {
    if window == 0 || id.is_empty() || id.len() > 128 || id.chars().any(char::is_control) {
        return Err(error("invalid singleton business identity"));
    }
    Ok(())
}

enum Change<T> {
    Commit(T),
    Unchanged(T),
}

impl SingletonEntity {
    /// Commit a pure state transition and its reply under a stable application
    /// (window, id). Supply canonical input including the command type and any
    /// application principal. Concurrent CAS retries may rerun the transition.
    /// The callback receives the latest value and returns (new value, reply).
    pub fn apply_command<'a>(
        &'a self,
        window: u64,
        id: &'a str,
        input: &'a [u8],
        timeout: Duration,
        transition: impl Fn(&[u8]) -> ActorResult<(Vec<u8>, Vec<u8>)> + Send + Sync + 'a,
    ) -> BoxedFuture<'a, ActorResult<Vec<u8>>> {
        let transition = Owned::new(transition);
        Box::pin(async move {
            if let Err(invalid) = validate_id(window, id) {
                return transition.finish(Err(invalid));
            }
            let digest: [u8; 32] = Sha256::digest(input).into();
            let result = self
                .change_commands(timeout, |journal| {
                    if window <= u64::from_be_bytes(journal.through) {
                        return Err(error("singleton business window retired"));
                    }
                    if let Some(r) = journal
                        .receipts
                        .iter()
                        .find(|r| r.window == window && r.id == id)
                    {
                        if r.input != digest {
                            return Err(error("singleton business identity conflict"));
                        }
                        return Ok(Change::Unchanged(r.reply.clone()));
                    }
                    let (state, reply) = call(|| (transition.get())(journal.value()))??;
                    if state.len() > MAX_VALUE_BYTES || reply.len() > MAX_VALUE_BYTES {
                        return Err(error("singleton command state capacity exhausted"));
                    }
                    journal.state = state;
                    journal.receipts.push(Receipt {
                        window,
                        id: id.into(),
                        input: digest,
                        reply: reply.clone(),
                    });
                    Ok(Change::Commit(reply))
                })
                .await;
            transition.finish(result)
        })
    }

    /// Call after all producers have durably acknowledged these windows.
    /// The inclusive floor also rejects unseen IDs in retired windows.
    pub async fn retire_commands(&self, through: u64, timeout: Duration) -> ActorResult<()> {
        self.change_commands(timeout, |journal| {
            if through <= u64::from_be_bytes(journal.through) {
                return Ok(Change::Unchanged(()));
            }
            journal.through = through.to_be_bytes();
            journal.receipts.retain(|r| r.window > through);
            Ok(Change::Commit(()))
        })
        .await
    }

    async fn change_commands<T>(
        &self,
        timeout: Duration,
        change: impl Fn(&mut SingletonCommandState) -> ActorResult<Change<T>>,
    ) -> ActorResult<T> {
        if timeout.is_zero() || timeout > Duration::from_secs(60) {
            return Err(error("invalid singleton command timeout"));
        }
        let end = Instant::now() + timeout;
        let remaining = || {
            end.checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .ok_or(ActorError::Timeout)
        };
        loop {
            self.revision()?;
            let status = self
                .authority
                .directory
                .read_value(&self.authority.path, remaining()?)
                .await
                .map_err(|e| error(e.to_string()))?;
            let OwnershipStatus::Applied {
                outcome:
                    OwnershipOutcome::ValueObserved {
                        ownership: Some(owner),
                        value,
                    },
                ..
            } = status
            else {
                return Err(error("missing singleton command authority"));
            };
            if !(self.epoch()..=self.revision()?).contains(&owner.generation) {
                tokio::time::sleep_until(end.min(Instant::now() + Duration::from_millis(5))).await;
                continue;
            }
            let prior = value.as_ref().map(|v| v.revision);
            let mut journal = SingletonCommandState::from_value(value.as_ref())?;
            let result = match change(&mut journal)? {
                Change::Unchanged(result) => {
                    self.revision()?;
                    return Ok(result);
                }
                Change::Commit(result) => result,
            };
            let bytes = journal.encode()?;
            // Transport receipts are scoped to a physical host. A fresh committed
            // value revision proves all writes based on earlier views obsolete.
            let window = prior
                .unwrap_or(0)
                .checked_add(1)
                .ok_or_else(|| error("singleton command revision exhausted"))?;
            if let Some(revision) = prior {
                self.retire_write_windows(revision, remaining()?).await?;
            }
            let status = self
                .write_in_window(
                    window,
                    &uuid::Uuid::new_v4().to_string(),
                    owner.generation,
                    prior,
                    bytes,
                    remaining()?,
                )
                .await?;
            match status {
                OwnershipStatus::Applied {
                    outcome: OwnershipOutcome::ValueChanged { .. },
                    ..
                } => {
                    self.revision()?;
                    return Ok(result);
                }
                OwnershipStatus::Applied {
                    outcome:
                        OwnershipOutcome::Rejected {
                            reason:
                                OwnershipRejection::ValueRevisionConflict
                                | OwnershipRejection::GenerationConflict,
                            ..
                        },
                    ..
                }
                | OwnershipStatus::Retired => continue,
                other => {
                    return Err(error(format!(
                        "singleton command write rejected: {other:?}"
                    )))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn stored(bytes: Vec<u8>) -> OwnershipValue {
        OwnershipValue {
            revision: 17,
            value: bytes.into(),
        }
    }
    #[test]
    fn baseline_preserves_opaque_bytes_and_retirement_at_the_capacity_limit() {
        let overhead = SingletonCommandState::encode_baseline(&[0; 300], 0)
            .unwrap()
            .len()
            - 300;
        let data = vec![255; MAX_VALUE_BYTES - overhead];
        let bytes = SingletonCommandState::encode_baseline(&data, u64::MAX).unwrap();
        assert_eq!(bytes.len(), MAX_VALUE_BYTES);
        let value = SingletonCommandState::from_value(Some(&stored(bytes))).unwrap();
        assert_eq!(value.value(), data);
        assert_eq!(u64::from_be_bytes(value.through), u64::MAX);
        assert!(SingletonCommandState::encode_baseline(&vec![0; data.len() + 1], 0).is_err());
    }
    #[test]
    fn malformed_receipts_and_legacy_data_never_become_empty_journals() {
        assert!(SingletonCommandState::from_value(Some(&stored(vec![1, 2, 3]))).is_err());
        let receipt = || Receipt {
            window: 2,
            id: "op".into(),
            input: [0; 32],
            reply: vec![7],
        };
        let journal = SingletonCommandState {
            through: 0_u64.to_be_bytes(),
            state: vec![9],
            receipts: vec![receipt(), receipt()],
        };
        assert!(
            SingletonCommandState::from_value(Some(&stored(journal.encode().unwrap()))).is_err()
        );
        let journal = SingletonCommandState {
            through: 2_u64.to_be_bytes(),
            receipts: vec![receipt()],
            ..journal
        };
        assert!(
            SingletonCommandState::from_value(Some(&stored(journal.encode().unwrap()))).is_err()
        );
        let mut bytes = SingletonCommandState::encode_baseline(&[7], 1).unwrap();
        bytes.push(0);
        assert!(SingletonCommandState::from_value(Some(&stored(bytes))).is_err());
    }
}
