// SPDX-License-Identifier: AGPL-3.0-only
use crate::RemoteError;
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
        state.closed && state.pending == 0 && !state.uncertain
    }

    pub fn close(&self) {
        self.0.send_modify(|s| s.closed = true);
    }

    /// Returns false when a queued call lost its connection before a target receipt.
    pub async fn wait(&self) -> bool {
        let mut updates = self.0.subscribe();
        let state = updates
            .wait_for(|s| s.closed && (s.pending == 0 || s.uncertain))
            .await
            .expect("source owns watch sender");
        !state.uncertain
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
        }))
    }
}

pub(crate) struct WireCall {
    drain: WireDrain,
    completion_tell: bool,
    queued: AtomicBool,
    received: AtomicBool,
}

impl WireCall {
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
            s.uncertain |= self.queued() && !self.received.load(Ordering::Acquire);
        });
    }
}
