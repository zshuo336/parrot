// SPDX-License-Identifier: AGPL-3.0-only
use super::*;

pub(in super::super) const MAGIC: &[u8] = b"\xffOWN\x02";

pub(in super::super) fn is_epoch(s: &str) -> bool {
    s.len() == 16
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(in super::super) fn scope(resource: &str) -> [u8; 32] {
    Sha256::digest(resource.as_bytes()).into()
}

pub(in super::super) fn parts(key: &str) -> Option<([u8; 32], &str, &str)> {
    let (scope, rest) = key.strip_prefix('\0')?.split_once('/')?;
    let (epoch, id) = rest.split_once('/')?;
    let mut digest = [0; 32];
    hex::decode_to_slice(scope, &mut digest).ok()?;
    Some((digest, epoch, id))
}

pub(in super::super) fn validate_stored_id(
    client: &str,
    id: &str,
) -> Result<(), DirectoryApplyError> {
    if !id.starts_with('\0') {
        return super::super::request::identity(client, id);
    }
    let Some((digest, epoch, original)) = parts(id) else {
        return Err(DirectoryApplyError::Invalid(
            "invalid stored write window".into(),
        ));
    };
    if !is_epoch(epoch) || !id[1..].starts_with(&hex::encode(digest)) {
        return Err(DirectoryApplyError::Invalid(
            "noncanonical stored write window".into(),
        ));
    }
    super::super::request::identity(client, original)
}

fn validate(client: &str, id: &str, command: &OwnershipCommand) -> Result<(), DirectoryApplyError> {
    super::super::request::identity(client, id)?;
    command.validate()?;
    if !matches!(command, OwnershipCommand::WriteValue { .. }) {
        return Err(DirectoryApplyError::Invalid(
            "write window requires WriteValue".into(),
        ));
    }
    Ok(())
}
pub(in super::super) fn key(resource: &str, window: u64, id: &str) -> String {
    format!("\0{}/{window:016x}/{id}", hex::encode(scope(resource)))
}
pub(in super::super) fn encode(
    client: &str,
    window: u64,
    id: &str,
    command: &OwnershipCommand,
) -> Result<Vec<u8>, DirectoryApplyError> {
    if window == 0 {
        return Err(DirectoryApplyError::Invalid(
            "write windows start at 1".into(),
        ));
    }
    validate(client, id, command)?;
    let write = (client, window, id, command);
    let mut bytes = MAGIC.to_vec();
    bincode::serde::encode_into_std_write(write, &mut bytes, bincode::config::standard())
        .map_err(|e| DirectoryApplyError::Invalid(e.to_string()))?;
    if bytes.len() > MAX_WIRE {
        return Err(DirectoryApplyError::Capacity);
    }
    Ok(bytes)
}
pub(super) fn decode(payload: &[u8]) -> Result<Request, DirectoryApplyError> {
    let (client, window, id, command): (String, u64, String, OwnershipCommand) =
        parrot_api::message::serde_remote_deserialize_with_limits(payload, limits())
            .map_err(DirectoryApplyError::Invalid)?;
    validate(&client, &id, &command)?;
    if window == 0 {
        return Err(DirectoryApplyError::Invalid(
            "write windows start at 1".into(),
        ));
    }
    Ok(Request {
        takeover: false,
        id: key(command.resource(), window, &id),
        client,
        digest: command.digest()?,
        command,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        handshake::HandshakeBody,
        roles::directory::network::{DirectoryTiming, NetworkDirectory},
        transport::{memory::MemoryTransport, Transport},
        Frame, LocalLookup, RemoteConfig,
    };
    struct Empty;
    #[async_trait::async_trait]
    impl LocalLookup for Empty {
        async fn lookup(&self, _: &str) -> Option<parrot_api::types::BoxedActorRef> {
            None
        }
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn window_retry_after_real_commit_and_lost_wire_reply_returns_original_revision() {
        lost_reply(false).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shard_release_retry_after_lost_wire_reply_returns_original_generation() {
        lost_reply(true).await;
    }
    async fn lost_reply(release: bool) {
        let root = tempfile::tempdir().unwrap();
        let uuid = uuid::Uuid::new_v4().to_string();
        let host_id = format!("dir-{uuid}");
        let mut host = NetworkDirectory::start_with_timing(
            root.path(),
            "group",
            RemoteConfig::mem(&host_id),
            vec![],
            Arc::new(Empty),
            DirectoryTiming {
                election_ms: 100,
                heartbeat_ms: 20,
                rpc_timeout_ms: 500,
            },
        )
        .await
        .unwrap();
        let remote =
            RemoteActorSystem::new(RemoteConfig::mem(format!("caller-{uuid}")), Arc::new(Empty))
                .unwrap();
        remote.start().await.unwrap();
        let direct =
            OwnershipClusterClient::new(remote.clone(), "group", vec![NodeAddr::mem(host_id)])
                .unwrap();
        let timeout = Duration::from_secs(5);
        let result = direct
            .submit_and_wait(
                "claim",
                &OwnershipCommand::Claim {
                    resource: "entity".into(),
                    expected: None,
                },
                timeout,
            )
            .await
            .unwrap();
        let OwnershipStatus::Applied {
            outcome: OwnershipOutcome::Changed(record),
            ..
        } = result
        else {
            panic!("{result:?}")
        };
        let command = if release {
            OwnershipCommand::Release {
                resource: record.resource,
                expected: record.generation,
            }
        } else {
            OwnershipCommand::WriteValue {
                resource: record.resource,
                generation: record.generation,
                expected_revision: None,
                value: b"committed".to_vec(),
            }
        };
        let name = format!("relay-{uuid}");
        let (inbound, mut rx) = tokio::sync::mpsc::channel(4);
        let (stop, _) = tokio::sync::watch::channel(false);
        let relay = MemoryTransport::new(
            HandshakeBody {
                node_id: name.clone(),
                ..Default::default()
            },
            inbound,
            Arc::new(|_| {}),
            stop,
            None,
        )
        .unwrap();
        let route = NodeAddr::mem(name);
        tokio::try_join!(remote.connect(&route), relay.accept()).unwrap();
        let client = OwnershipClusterClient::new(remote.clone(), "group", vec![route])
            .unwrap()
            .with_attempt_timeout(Duration::from_millis(300))
            .unwrap();
        let task = tokio::spawn(async move {
            if release {
                client.submit_shard_control(&uuid, &command, timeout).await
            } else {
                client.write_in_window(1, &uuid, &command, timeout).await
            }
        });
        let handle = host.handle();
        let (first, _, caller) = tokio::time::timeout(timeout, rx.recv())
            .await
            .unwrap()
            .unwrap();
        let original = receive(&handle, &caller, first.split_reply_to().unwrap().1)
            .await
            .unwrap();
        let OwnershipStatus::Applied {
            index, ref outcome, ..
        } = original
        else {
            panic!("{original:?}")
        };
        if release {
            assert!(
                matches!(outcome,OwnershipOutcome::Changed(r) if r.holder.is_none() && r.generation==index)
            );
        } else {
            assert!(
                matches!(outcome,OwnershipOutcome::ValueChanged{value,..} if value.revision==index)
            );
        }
        // The real Directory committed, but the relay drops the first reply.
        let (second, back, caller2) = tokio::time::timeout(timeout, rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(caller2, caller);
        assert_eq!(second.payload, first.payload);
        assert_ne!(second.header.correlation_id, first.header.correlation_id);
        let retry = receive(&handle, &caller2, second.split_reply_to().unwrap().1).await;
        assert_eq!(retry.as_ref().unwrap(), &original);
        let bytes = bincode::serde::encode_to_vec(retry, bincode::config::standard()).unwrap();
        back.send(Frame::reply(
            second.header.correlation_id,
            &second.path,
            REPLY_KEY,
            bytes.into(),
        ))
        .await
        .unwrap();
        assert_eq!(task.await.unwrap().unwrap(), original);
        assert_eq!(handle.compact().await.unwrap(), index);
        relay.shutdown().await;
        remote.shutdown().await.unwrap();
        host.close().await.unwrap();
    }
}
