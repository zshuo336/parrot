// SPDX-License-Identifier: AGPL-3.0-only
use super::receipts::{Probe, Status, LIMIT};
use crate::RemoteError;
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::sync::watch;

#[derive(Default)]
struct State {
    closed: bool,
    pending: usize,
    uncertain: bool,
    probes: HashMap<[u8; 16], Arc<Probe>>,
}

/// Admission and target completion receipts shared by every alias of a source instance.
#[derive(Clone)]
pub struct WireDrain(Arc<watch::Sender<State>>);

impl Default for WireDrain {
    fn default() -> Self {
        Self(Arc::new(watch::channel(State::default()).0))
    }
}

impl WireDrain {
    pub fn is_closed(&self) -> bool {
        self.0.borrow().closed
    }

    /// Once this is true, the sealed source can never admit another call.
    pub fn is_drained(&self) -> bool {
        let state = self.0.borrow();
        state.closed && state.pending == 0 && state.probes.is_empty() && !state.uncertain
    }

    pub fn close(&self) {
        self.0.send_modify(|s| s.closed = true);
    }

    /// Wait for live calls and query detached, tracked calls on the current direct link.
    pub async fn wait(&self) -> bool {
        use futures::{stream, StreamExt};
        let mut updates = self.0.subscribe();
        loop {
            let probes = {
                let state = updates
                    .wait_for(|s| {
                        s.closed && (s.uncertain || s.pending == 0 || !s.probes.is_empty())
                    })
                    .await
                    .expect("source owns watch sender");
                if state.uncertain {
                    return false;
                }
                if state.probes.is_empty() {
                    return true;
                }
                state.probes.values().cloned().collect::<Vec<_>>()
            };
            let mut results = stream::iter(probes)
                .map(|probe| async move {
                    let status = probe.status().await;
                    (probe, status)
                })
                .buffer_unordered(8);
            let mut unknown = false;
            while let Some((probe, status)) = results.next().await {
                match status {
                    Status::Complete => {
                        probe.confirmed.store(true, Ordering::Release);
                        self.0
                            .send_if_modified(|s| s.probes.remove(&probe.id).is_some());
                    }
                    Status::Unknown => unknown |= self.0.borrow().probes.contains_key(&probe.id),
                    Status::Running => {}
                }
            }
            if unknown {
                return false;
            }
            if !self.0.borrow().probes.is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    }

    pub(crate) fn admit(&self, completion_tell: bool) -> Result<Arc<WireCall>, RemoteError> {
        if !self.0.send_if_modified(|s| {
            if s.closed {
                return false;
            }
            s.pending += 1;
            true
        }) {
            return Err(RemoteError::Transport("source instance is draining".into()));
        }
        Ok(Arc::new(WireCall {
            drain: self.clone(),
            completion_tell,
            queued: AtomicBool::new(false),
            received: AtomicBool::new(false),
            probe: Default::default(),
        }))
    }
}

pub(crate) struct WireCall {
    drain: WireDrain,
    completion_tell: bool,
    queued: AtomicBool,
    received: AtomicBool,
    probe: std::sync::OnceLock<Arc<Probe>>,
}

impl WireCall {
    pub(crate) fn attach(&self, probe: Arc<Probe>) -> Result<(), RemoteError> {
        let state = self.drain.0.borrow();
        if state.pending.saturating_add(state.probes.len()) > LIMIT {
            return Err(RemoteError::OutboundFull);
        }
        self.probe.set(probe).ok().expect("one receipt per call");
        Ok(())
    }
    pub(crate) fn detached(&self) {
        if let Some(probe) = self.probe.get() {
            self.drain.0.send_if_modified(|s| {
                if self.received.load(Ordering::Acquire) || probe.confirmed.load(Ordering::Acquire)
                {
                    return false;
                }
                s.probes.insert(probe.id, probe.clone()).is_none()
            });
        }
    }
    pub(crate) fn queued(&self) -> bool {
        self.queued.load(Ordering::Acquire)
    }
    pub(crate) fn mark_queued(&self) {
        self.queued.store(true, Ordering::Release);
    }
    pub(crate) fn local_completed(&self) {
        self.received.store(true, Ordering::Release);
    }
    pub(crate) fn observe_reply(&self, reply: &crate::registry::ReplyPayload) {
        use crate::{registry::ReplyPayload, ErrCode};
        let terminal = match reply {
            ReplyPayload::Ok(bytes, key) => {
                !self.completion_tell
                    || (key == crate::frame::TELL_COMPLETION_KEY && bytes.is_empty())
            }
            // These failures reject before handler admission. For ambiguous
            // wire errors keep the outcome unknown even on an authenticated link.
            ReplyPayload::Err(code, _) => matches!(
                code,
                ErrCode::ActorNotFound
                    | ErrCode::Forbidden
                    | ErrCode::UnknownTypeKey
                    | ErrCode::Overloaded
            ),
        };
        self.received.store(terminal, Ordering::Release);
    }
}

impl Drop for WireCall {
    fn drop(&mut self) {
        self.drain.0.send_modify(|s| {
            s.pending -= 1;
            let lost = self.queued() && !self.received.load(Ordering::Acquire);
            if let Some(probe) = self.probe.get() {
                if lost && !probe.confirmed.load(Ordering::Acquire) {
                    s.probes.insert(probe.id, probe.clone());
                } else {
                    s.probes.remove(&probe.id);
                }
            } else {
                s.uncertain |= lost;
            }
        });
    }
}
