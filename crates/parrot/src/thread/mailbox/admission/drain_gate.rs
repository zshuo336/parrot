// SPDX-License-Identifier: AGPL-3.0-only
//! Optional producer-side drain for actors that acknowledge lifecycle messages.
use super::{BoxedMessage, MailboxError};
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

// Tokio accepts a usize capacity and a u32 request for multiple permits.
const CAPACITY: u32 = if Semaphore::MAX_PERMITS < u32::MAX as usize {
    Semaphore::MAX_PERMITS as u32
} else {
    u32::MAX
};

/// One admission gate per actor generation. Business messages and lifecycle
/// controls pass through the same mailbox policy on every producer path.
#[derive(Debug)]
pub struct DrainGate(Arc<Semaphore>);

impl Default for DrainGate {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(CAPACITY as usize)))
    }
}

struct Admitted(BoxedMessage, OwnedSemaphorePermit);
pub(super) struct PendingDrain(BoxedMessage, Arc<Semaphore>);

impl DrainGate {
    /// Reserve the business message until processing finishes or it is discarded.
    pub fn admit(&self, message: BoxedMessage) -> Result<BoxedMessage, MailboxError> {
        let permit = self.0.clone().try_acquire_owned().map_err(|_| {
            MailboxError::PushError("business admission is closed or exhausted".into())
        })?;
        Ok(Box::new(Admitted(message, permit)))
    }

    /// Return this from MessageAdmission::prepare for a drain control message.
    /// The mailbox waits before enqueueing, so the actor can process earlier work.
    pub fn drain(&self, hook: BoxedMessage) -> BoxedMessage {
        Box::new(PendingDrain(hook, self.0.clone()))
    }

    /// Close permanently when the actor starts its drain hook or retires.
    pub fn close(&self) {
        self.0.close();
    }

    /// Keep the returned permit in scope until the actor has finished the call.
    pub fn unpack(message: BoxedMessage) -> (BoxedMessage, Option<OwnedSemaphorePermit>) {
        match message.downcast::<Admitted>() {
            Ok(admitted) => (admitted.0, Some(admitted.1)),
            Err(raw) => (raw, None),
        }
    }
}

impl PendingDrain {
    pub(super) async fn wait(self) -> BoxedMessage {
        // FIFO permit acquisition excludes new business while this future is
        // pending. Cancellation or failed enqueue releases the exclusive claim.
        match self.1.acquire_many_owned(CAPACITY).await {
            Ok(exclusive) => Box::new(Admitted(self.0, exclusive)),
            Err(_) => self.0, // Already closed. Allow repeated lifecycle receipts.
        }
    }
}
