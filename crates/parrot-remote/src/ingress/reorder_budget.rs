//! One node ledger, retained through queueing, buffering and actual delivery.
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::frame::Frame;

#[derive(Debug)]
pub(super) struct Budget {
    limits: Usage,
    streams: Arc<Semaphore>,
    frames: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}

#[derive(Debug)]
struct Usage {
    streams: usize,
    frames: usize,
    bytes: usize,
}

#[derive(Debug)]
pub(super) struct Permit {
    _bytes: Option<OwnedSemaphorePermit>,
    _slot: OwnedSemaphorePermit,
}

#[derive(Debug)]
pub(super) struct Pending {
    pub credit: Option<crate::transport::tell_window::ReturnCredit>,
    pub frame: Frame,
    pub permit: Permit,
    /// The registered source matched the direct mTLS connection at admission.
    pub direct_source: bool,
}

impl Budget {
    pub fn new(streams: usize, frames: usize, bytes: usize) -> Option<Arc<Self>> {
        let max = (usize::MAX >> 3).min(u32::MAX as usize);
        if [streams, frames, bytes]
            .iter()
            .any(|&value| value == 0 || value > max)
        {
            return None;
        }
        Some(Arc::new(Self {
            limits: Usage {
                streams,
                frames,
                bytes,
            },
            streams: Arc::new(Semaphore::new(streams)),
            frames: Arc::new(Semaphore::new(frames)),
            bytes: Arc::new(Semaphore::new(bytes)),
        }))
    }

    pub fn is_empty(&self) -> bool {
        self.usage() == (0, 0, 0)
    }

    pub fn usage(&self) -> (usize, usize, usize) {
        (
            self.limits.streams - self.streams.available_permits(),
            self.limits.frames - self.frames.available_permits(),
            self.limits.bytes - self.bytes.available_permits(),
        )
    }

    pub fn stream(&self) -> Option<Permit> {
        Some(Permit {
            _bytes: None,
            _slot: self.streams.clone().try_acquire_owned().ok()?,
        })
    }

    pub fn frame(&self, bytes: usize) -> Option<Permit> {
        let slot = self.frames.clone().try_acquire_owned().ok()?;
        let bytes = self
            .bytes
            .clone()
            .try_acquire_many_owned(bytes.try_into().ok()?)
            .ok()?;
        Some(Permit {
            _bytes: Some(bytes),
            _slot: slot,
        })
    }

    /// A dispatch lane can wait at most once. Take both FIFO semaphores in
    /// the same order as immediate admissions. Cancellation returns any slot
    /// reserved while waiting for bytes.
    pub async fn wait_frame(&self, bytes: usize) -> Option<Permit> {
        if bytes > self.limits.bytes {
            return None;
        }
        let slot = self.frames.clone().acquire_owned().await.ok()?;
        let bytes = self
            .bytes
            .clone()
            .acquire_many_owned(bytes as u32)
            .await
            .ok()?;
        Some(Permit {
            _bytes: Some(bytes),
            _slot: slot,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;

    #[tokio::test]
    async fn byte_waiters_keep_their_turn_and_cancel_without_leaking_a_slot() {
        let budget = Budget::new(1, 4, 10).unwrap();
        let held = budget.frame(6).unwrap();
        let mut large = Box::pin(budget.wait_frame(8));
        let mut small = Box::pin(budget.wait_frame(2));
        assert!(large.as_mut().now_or_never().is_none());
        assert!(small.as_mut().now_or_never().is_none());
        assert!(budget.frame(1).is_none());
        assert!(budget.wait_frame(11).now_or_never().unwrap().is_none());
        drop(large);
        let small = small.now_or_never().unwrap().unwrap();
        assert_eq!(budget.usage(), (0, 2, 8));
        drop((held, small));
        assert!(budget.is_empty());
    }

    #[tokio::test]
    async fn frame_waiters_admit_in_order_and_release_all_bytes() {
        let budget = Budget::new(1, 1, 30).unwrap();
        let held = budget.frame(10).unwrap();
        let mut first = Box::pin(budget.wait_frame(20));
        let mut second = Box::pin(budget.wait_frame(30));
        assert!(first.as_mut().now_or_never().is_none());
        assert!(second.as_mut().now_or_never().is_none());
        drop(held);
        assert!(second.as_mut().now_or_never().is_none());
        drop(first.now_or_never().unwrap().unwrap());
        drop(second.now_or_never().unwrap().unwrap());
        assert!(budget.is_empty());
    }
}
