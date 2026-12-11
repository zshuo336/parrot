// SPDX-License-Identifier: AGPL-3.0-only
//! Link-local flow control for ordinary sequenced TELL. A returned credit
//! frees capacity after receiver disposition; it is not a delivery receipt.
use std::sync::{Arc, Mutex};

use super::{Frame, RemoteError, RuntimeKnobs};
use crate::frame::frame_type;
use tokio::sync::{Notify, Semaphore, SemaphorePermit};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Limits {
    pub frames: u32,
    pub bytes: u32,
}

impl Limits {
    pub(super) fn configured(knobs: RuntimeKnobs) -> Self {
        let frames = knobs
            .inbound_dispatch_per_connection
            .min(knobs.inbound_dispatch_capacity)
            .min(knobs.reorder_frame_capacity);
        Self {
            frames: (frames / 2).clamp(1, 32) as u32,
            bytes: knobs
                .inbound_dispatch_bytes
                .min(knobs.reorder_byte_capacity)
                .min(Semaphore::MAX_PERMITS)
                .min(u32::MAX as usize) as u32,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Window {
    frames: Semaphore,
    bytes: Semaphore,
    limit: Limits,
    sent: Mutex<(u32, u32)>,
    received: Mutex<(u32, u32)>,
    local: Limits,
    returned: Mutex<(u32, u32)>,
    ready: Notify,
}

pub(crate) struct Reservation<'a> {
    window: &'a Window,
    frame: SemaphorePermit<'a>,
    bytes: SemaphorePermit<'a>,
}

impl Reservation<'_> {
    pub(crate) fn publish(self) {
        let mut sent = self.window.sent.lock().unwrap();
        sent.0 += 1;
        sent.1 += self.bytes.num_permits() as u32;
        self.frame.forget();
        self.bytes.forget();
    }
}

impl Window {
    pub(super) fn new(local: Limits, peer: Limits) -> Self {
        Self {
            frames: Semaphore::new(peer.frames as usize),
            bytes: Semaphore::new(peer.bytes as usize),
            limit: peer,
            local,
            sent: Default::default(),
            received: Default::default(),
            returned: Default::default(),
            ready: Notify::new(),
        }
    }

    pub(crate) async fn reserve(&self, size: u32) -> Result<Reservation<'_>, RemoteError> {
        if size > self.limit.bytes {
            return Err(RemoteError::OutboundFull);
        }
        let frame = self.frames.acquire().await.expect("open window");
        let bytes = self.bytes.acquire_many(size).await.expect("open window");
        Ok(Reservation {
            window: self,
            frame,
            bytes,
        })
    }

    pub(super) fn acknowledge(&self, frames: u32, bytes: u32) -> bool {
        let mut sent = self.sent.lock().unwrap();
        if frames == 0
            || bytes == 0
            || frames > sent.0
            || bytes > sent.1
            || ((frames == sent.0) != (bytes == sent.1))
        {
            return false;
        }
        sent.0 -= frames;
        sent.1 -= bytes;
        drop(sent);
        self.bytes.add_permits(bytes as usize);
        self.frames.add_permits(frames as usize);
        true
    }

    // The shared node dispatch and reorder budgets also govern competition between links.
    pub(crate) fn accept(self: &Arc<Self>, bytes: u32) -> Option<ReturnCredit> {
        let mut received = self.received.lock().unwrap();
        if received.0 == self.local.frames || bytes > self.local.bytes - received.1 {
            return None;
        }
        received.0 += 1;
        received.1 += bytes;
        Some(ReturnCredit(self.clone(), bytes))
    }

    pub(super) async fn credit_frame(&self) -> Frame {
        loop {
            self.ready.notified().await;
            let (frames, bytes) = std::mem::take(&mut *self.returned.lock().unwrap());
            if frames != 0 {
                let mut received = self.received.lock().unwrap();
                received.0 -= frames;
                received.1 -= bytes;
                let mut frame = Frame::heartbeat_ack();
                frame.header.frame_type = frame_type::TELL_CREDIT;
                frame.header.correlation_id = (u64::from(frames) << 32) | u64::from(bytes);
                return frame;
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct ReturnCredit(Arc<Window>, u32);

impl Drop for ReturnCredit {
    fn drop(&mut self) {
        let mut returned = self.0.returned.lock().unwrap();
        returned.0 += 1;
        returned.1 += self.1;
        drop(returned);
        self.0.ready.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;

    #[tokio::test]
    async fn cancelled_wait_and_unpublished_reservation_restore_capacity() {
        let limits = Limits {
            frames: 2,
            bytes: 128,
        };
        let window = Arc::new(Window::new(limits, limits));
        window.reserve(100).await.unwrap().publish();
        assert!(window.reserve(32).now_or_never().is_none());
        drop(window.reserve(28).await.unwrap());
        assert!(!window.acknowledge(1, 28));
        assert!(window.acknowledge(1, 100));
        assert!(!window.acknowledge(1, 100));
        assert!(matches!(
            window.reserve(129).await,
            Err(RemoteError::OutboundFull)
        ));
        window.reserve(128).await.unwrap().publish();
        assert!(window.reserve(1).now_or_never().is_none());
    }

    #[tokio::test]
    async fn receiver_returns_only_retired_frames_and_coalesces_bytes() {
        let limits = Limits {
            frames: 2,
            bytes: 160,
        };
        let window = Arc::new(Window::new(limits, limits));
        let a = window.accept(70).unwrap();
        assert!(window.accept(91).is_none());
        let b = window.accept(75).unwrap();
        assert!(window.accept(1).is_none());
        assert!(window.credit_frame().now_or_never().is_none());
        drop((b, a));
        let credit = window.credit_frame().await;
        assert_eq!(credit.header.correlation_id, (2u64 << 32) | 145);
        assert!(window.credit_frame().now_or_never().is_none());
        assert!(window.accept(160).is_some());
    }
}
