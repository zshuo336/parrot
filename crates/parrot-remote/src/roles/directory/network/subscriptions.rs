// SPDX-License-Identifier: AGPL-3.0-only
use super::{FrameSender, NetworkDirectoryError, Result};
use crate::roles::directory::{nodes::Nodes, DirectoryState};
use std::time::{Duration, Instant};

const MAX_SUBSCRIPTIONS: usize = 4096;
const MAX_PER_NODE: usize = 256;

struct Subscription {
    key: String,
    peer: FrameSender,
    version: u64,
    expires: Instant,
}

#[derive(Default)]
pub(super) struct Subscriptions {
    entries: Vec<Subscription>,
    last_revision: u64,
    next_sweep: Option<Instant>,
}

impl Subscriptions {
    pub(super) fn register(
        &mut self,
        key: String,
        peer: FrameSender,
        version: u64,
        ttl_s: u32,
    ) -> Result<()> {
        let expires = Instant::now() + Duration::from_secs(ttl_s.into());
        self.entries.retain(|s| !s.peer.is_closed());
        let mut node_count = 0;
        for sub in &mut self.entries {
            if sub.peer.node_id() == peer.node_id() {
                node_count += 1;
                if sub.key == key && sub.peer.same_connection(&peer) {
                    sub.version = version;
                    sub.expires = expires;
                    return Ok(());
                }
            }
        }
        if node_count >= MAX_PER_NODE || self.entries.len() >= MAX_SUBSCRIPTIONS {
            return Err(NetworkDirectoryError::Capacity);
        }
        self.entries.push(Subscription {
            key,
            peer,
            version,
            expires,
        });
        Ok(())
    }

    pub(super) fn publish<N: Nodes>(&mut self, state: &DirectoryState<N>) {
        let now = Instant::now();
        if state.version == self.last_revision && self.next_sweep.is_some_and(|t| t > now) {
            return;
        }
        self.last_revision = state.version;
        self.next_sweep = Some(now + Duration::from_secs(1));
        self.entries.retain(|s| {
            if s.peer.is_closed() {
                return false;
            }
            let version = match state.nodes.revision(&s.key) {
                Some(version) if version == s.version && now < s.expires => return true,
                Some(version) => version,
                None => state.version,
            };
            // The disk owner never waits for a writer. Keep undelivered notices
            // on backpressure and compute the latest applied version on retry.
            match crate::resolve::invalidate_frame(&s.key, version)
                .and_then(|frame| s.peer.send_frame_sync(frame))
            {
                Ok(()) => false,
                Err(crate::RemoteError::OutboundFull) => {
                    self.next_sweep = Some(now + super::TICK);
                    true
                }
                Err(_) => {
                    s.peer.close();
                    false
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        roles::directory::{DirEntry, DirectorySm},
        Frame,
    };
    use tokio::sync::mpsc;

    #[test]
    fn full_writer_retries_latest_applied_version_after_capacity_returns() {
        let (tx, mut rx) = mpsc::channel(1);
        let peer = FrameSender::new(tx, "client");
        peer.send_frame_sync(Frame::heartbeat()).unwrap();
        let mut watches = Subscriptions::default();
        watches
            .register("worker".into(), peer.clone(), 1, 3600)
            .unwrap();
        let mut state = DirectorySm {
            version: 2,
            ..Default::default()
        };
        state.nodes.insert(
            "worker".into(),
            DirEntry {
                endpoints: vec!["mem://worker".into()],
                ttl_s: 3600,
                version: 2,
            },
        );
        watches.publish(&state);
        state.version = 3;
        state.nodes.clear();
        watches.publish(&state);
        assert!(!peer.is_closed());
        assert_eq!(rx.try_recv().unwrap(), Frame::heartbeat());
        watches.next_sweep = None;
        watches.publish(&state);
        let frame = rx.try_recv().unwrap();
        assert_eq!(
            crate::resolve::decode_invalidate(&frame.payload)
                .unwrap()
                .version,
            3
        );
        assert!(watches.entries.is_empty());
    }

    #[test]
    fn repeated_queries_share_one_slot_and_closed_connections_release_capacity() {
        let (tx, _rx) = mpsc::channel(1);
        let peer = FrameSender::new(tx, "reader");
        let mut watches = Subscriptions::default();
        for i in 0..MAX_PER_NODE {
            watches
                .register(i.to_string(), peer.clone(), 1, 3600)
                .unwrap();
        }
        watches.register("0".into(), peer.clone(), 2, 3600).unwrap();
        let (tx, _other_rx) = mpsc::channel(1);
        let other = FrameSender::new(tx, "reader");
        assert!(matches!(
            watches.register("0".into(), other.clone(), 2, 3600),
            Err(NetworkDirectoryError::Capacity)
        ));
        peer.close();
        watches.register("0".into(), other, 2, 3600).unwrap();
        assert_eq!(watches.entries.len(), 1);
    }
}
