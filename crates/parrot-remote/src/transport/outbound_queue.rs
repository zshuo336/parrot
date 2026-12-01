// SPDX-License-Identifier: AGPL-3.0-only
use super::{Frame, RemoteError, RuntimeKnobs};
use std::sync::Arc;
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};

#[derive(Clone)]
pub(super) struct Budget {
    frames: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}

impl Budget {
    pub(super) fn new(knobs: RuntimeKnobs) -> Self {
        let max = Semaphore::MAX_PERMITS.min(u32::MAX as usize);
        Self {
            frames: Arc::new(Semaphore::new(knobs.outbound_frames.min(max))),
            bytes: Arc::new(Semaphore::new(knobs.outbound_bytes.min(max))),
        }
    }

    fn charge(&self, body: u32) -> Result<Charge, RemoteError> {
        let frames = self
            .frames
            .clone()
            .try_acquire_owned()
            .map_err(|_| RemoteError::OutboundFull)?;
        let bytes = self
            .bytes
            .clone()
            .try_acquire_many_owned(body + 4)
            .map_err(|_| RemoteError::OutboundFull)?;
        Ok(Charge { frames, bytes })
    }
}

pub(super) struct Charge {
    frames: OwnedSemaphorePermit,
    bytes: OwnedSemaphorePermit,
}

impl Charge {
    pub(super) fn merge(&mut self, other: Self) {
        self.frames.merge(other.frames);
        self.bytes.merge(other.bytes);
    }
}

pub(super) struct Queued {
    pub(super) frame: Frame,
    pub(super) charge: Option<Charge>,
}

impl From<Frame> for Queued {
    fn from(frame: Frame) -> Self {
        Self {
            frame,
            charge: None,
        }
    }
}

// Caller-provided Frame channels keep their public contract. Drivers own
// the charged channel so dropping their receiver also retires queued frames.
#[derive(Clone)]
pub(super) enum Writer {
    External(mpsc::Sender<Frame>),
    Managed(mpsc::Sender<Queued>, Budget),
}

pub(crate) struct Permit<'a>(Slot<'a>);

enum Slot<'a> {
    External(mpsc::Permit<'a, Frame>),
    Managed(mpsc::Permit<'a, Queued>, Charge),
}

impl Permit<'_> {
    pub(crate) fn send(self, frame: Frame) {
        match self.0 {
            Slot::External(slot) => slot.send(frame),
            Slot::Managed(slot, charge) => slot.send(Queued {
                frame,
                charge: Some(charge),
            }),
        }
    }
}

impl Writer {
    pub(super) fn same_channel(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::External(a), Self::External(b)) => a.same_channel(b),
            (Self::Managed(a, _), Self::Managed(b, _)) => a.same_channel(b),
            _ => false,
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        match self {
            Self::External(tx) => tx.is_closed(),
            Self::Managed(tx, _) => tx.is_closed(),
        }
    }

    pub(super) async fn closed(&self) {
        match self {
            Self::External(tx) => tx.closed().await,
            Self::Managed(tx, _) => tx.closed().await,
        }
    }

    pub(super) async fn reserve(&self, body: u32) -> Result<Permit<'_>, RemoteError> {
        let dropped = |_| RemoteError::Transport("writer dropped".into());
        match self {
            Self::External(tx) => Ok(Permit(Slot::External(tx.reserve().await.map_err(dropped)?))),
            Self::Managed(tx, budget) => {
                let charge = budget.charge(body)?;
                Ok(Permit(Slot::Managed(
                    tx.reserve().await.map_err(dropped)?,
                    charge,
                )))
            }
        }
    }

    pub(super) fn try_send(&self, frame: Frame, body: u32) -> Result<(), RemoteError> {
        fn send_error<T>(error: mpsc::error::TrySendError<T>) -> RemoteError {
            match error {
                mpsc::error::TrySendError::Full(_) => RemoteError::OutboundFull,
                mpsc::error::TrySendError::Closed(_) => {
                    RemoteError::Transport("writer dropped".into())
                }
            }
        }
        match self {
            Self::External(tx) => tx.try_send(frame).map_err(send_error),
            Self::Managed(tx, budget) => {
                let charge = budget.charge(body)?;
                tx.try_send(Queued {
                    frame,
                    charge: Some(charge),
                })
                .map_err(send_error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::FrameSender;
    use futures::FutureExt;

    #[tokio::test]
    async fn cancelling_a_queue_wait_releases_frame_and_full_encoded_length() {
        let frame = Frame::heartbeat();
        let bytes = frame.validate_size(crate::frame::MAX_FRAME_LEN).unwrap() as usize + 4;
        for (count, byte_limit) in [(2, 3 * bytes), (3, 2 * bytes)] {
            let budget = Budget::new(RuntimeKnobs {
                outbound_frames: count,
                outbound_bytes: byte_limit,
                ..Default::default()
            });
            let (a, _a_rx) = mpsc::channel(1);
            let (b, _b_rx) = mpsc::channel(2);
            let slow = FrameSender::with_writer(Writer::Managed(a, budget.clone()), None);
            let other = FrameSender::with_writer(Writer::Managed(b, budget), None);
            slow.send(frame.clone()).await.unwrap();
            let mut waiting = Box::pin(slow.send(frame.clone()));
            assert!(waiting.as_mut().now_or_never().is_none());
            assert!(matches!(
                other.send_frame_sync(frame.clone()),
                Err(RemoteError::OutboundFull)
            ));
            drop(waiting);
            other.send_frame_sync(frame.clone()).unwrap();
            // A request rejection leaves this writer usable. A terminal reply
            // which cannot leave the node must make connection loss observable.
            assert!(!other.is_closed());
            let reply = Frame::reply(42, "", "", bytes::Bytes::new());
            assert!(matches!(
                other.send(reply).await,
                Err(RemoteError::OutboundFull)
            ));
            assert!(other.is_closed());
        }
    }
}
