// SPDX-License-Identifier: AGPL-3.0-only
use super::{ComponentAddress, InstanceMessage};
use crate::{frame::Frame, registry::ReplyPayload, RemoteActorSystem};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    sync::{atomic::AtomicBool, Arc, Mutex, Weak},
    time::Duration,
};

pub(crate) const TRACKED: &str = "bin:parrot.component.TrackedInstance#v1";
pub(crate) const QUERY: &str = "bin:parrot.component.ReceiptQuery#v1";
pub(crate) const STATUS: &str = "bin:parrot.component.ReceiptStatus#v1";
pub(super) const LIMIT: usize = 4096;
type Id = [u8; 16];

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum Status {
    Unknown = 0,
    Running = 1,
    Complete = 2,
}

impl Status {
    pub(crate) fn response(self, id: &Id) -> bytes::Bytes {
        let mut bytes = bytes::BytesMut::with_capacity(17);
        bytes.extend_from_slice(id);
        bytes.extend_from_slice(&[self as u8]);
        bytes.freeze()
    }
}

pub(crate) fn scope(peer: &str, path: &str, message: &InstanceMessage<'_>) -> [u8; 32] {
    let mut hash = Sha256::new();
    for part in [
        peer.as_bytes(),
        path.as_bytes(),
        message.component.as_bytes(),
    ] {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    hash.update(message.generation);
    hash.finalize().into()
}

#[derive(Default)]
pub(crate) struct History {
    entries: Mutex<Entries>,
}

#[derive(Default)]
struct Entries {
    records: HashMap<Id, ([u8; 32], Status)>,
    completed: VecDeque<Id>,
}

impl History {
    pub(crate) fn begin(&self, id: Id, scope: [u8; 32]) -> Result<Execution<'_>, crate::ErrCode> {
        let mut entries = self.entries.lock().unwrap();
        if entries.records.contains_key(&id) {
            return Err(crate::ErrCode::ProtocolViolation);
        }
        if entries.records.len() >= LIMIT {
            let oldest = entries
                .completed
                .pop_front()
                .ok_or(crate::ErrCode::Overloaded)?;
            entries.records.remove(&oldest);
        }
        entries.records.insert(id, (scope, Status::Running));
        Ok(Execution {
            history: self,
            id,
            complete: false,
        })
    }
    pub(crate) fn status(&self, id: &Id, scope: [u8; 32]) -> Status {
        self.entries
            .lock()
            .unwrap()
            .records
            .get(id)
            .filter(|(owner, _)| owner == &scope)
            .map_or(Status::Unknown, |(_, status)| *status)
    }
}

pub(crate) struct Execution<'a> {
    history: &'a History,
    id: Id,
    complete: bool,
}
impl Execution<'_> {
    pub(crate) fn finish(mut self) {
        self.complete = true;
    }
}
impl Drop for Execution<'_> {
    fn drop(&mut self) {
        let mut entries = self.history.entries.lock().unwrap();
        if self.complete {
            entries
                .records
                .get_mut(&self.id)
                .expect("active execution")
                .1 = Status::Complete;
            entries.completed.push_back(self.id);
        } else {
            entries.records.remove(&self.id);
        }
    }
}

/// Only the read-only query can move to a replacement connection.
pub(crate) struct Probe {
    pub id: Id,
    pub confirmed: AtomicBool,
    pub system: Weak<RemoteActorSystem>,
    pub address: Arc<ComponentAddress>,
    pub cid: u64,
    pub callback_identity: Arc<()>,
}

impl Probe {
    pub async fn status(&self) -> Status {
        tokio::time::timeout(Duration::from_secs(1), self.read())
            .await
            .ok()
            .flatten()
            .unwrap_or(Status::Unknown)
    }
    async fn read(&self) -> Option<Status> {
        let system = self.system.upgrade()?;
        let address = &self.address;
        let peer = system.component_peer(&address.node).ok()?;
        let sender = peer.receipt_sender()?;
        let cid = system.callbacks.next_cid();
        let register = || system.callbacks.register_on(cid, &address.node, sender);
        let (rx, _lease) = match register() {
            Err(crate::RemoteError::CallbacksFull(_)) => {
                // A full table of detached calls must leave room for recovery.
                system
                    .callbacks
                    .remove_owned(self.cid, &self.callback_identity);
                register().ok()?
            }
            result => result.ok()?,
        };
        let message = InstanceMessage {
            generation: address.generation,
            component: &address.component,
            key: QUERY,
            payload: &self.id,
        };
        let bytes = bincode::serde::encode_to_vec(&message, bincode::config::standard()).ok()?;
        let path = crate::actor_path::qualify(&address.node, &address.path)?;
        sender
            .send(Frame::ask(cid, &path, QUERY, bytes.into(), None))
            .await
            .ok()?;
        match rx.await.ok()? {
            ReplyPayload::Ok(bytes, key)
                if key == STATUS && bytes.len() == 17 && bytes[..16] == self.id =>
            {
                match bytes[16] {
                    1 => Some(Status::Running),
                    2 => {
                        system
                            .callbacks
                            .remove_owned(self.cid, &self.callback_identity);
                        Some(Status::Complete)
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_evicted_and_ambiguous_receipts_stay_unknown() {
        let history = History::default();
        let scope = [5; 32];
        let id = |n: usize| (n as u128).to_be_bytes();
        let active = history.begin(id(0), scope).unwrap();
        assert_eq!(history.status(&id(0), scope), Status::Running);
        assert!(history.begin(id(0), scope).is_err());
        for n in 1..=LIMIT {
            history.begin(id(n), scope).unwrap().finish();
        }
        assert_eq!(history.status(&id(0), scope), Status::Running);
        assert_eq!(history.status(&id(1), scope), Status::Unknown);
        assert_eq!(history.status(&id(2), [6; 32]), Status::Unknown);
        assert_eq!(history.status(&id(2), scope), Status::Complete);
        assert_eq!(History::default().status(&id(2), scope), Status::Unknown);
        drop(active);
        assert_eq!(history.status(&id(0), scope), Status::Unknown);
    }
}
