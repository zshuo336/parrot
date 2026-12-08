//! Commit a nonblocking send before invoking receiver callbacks.
use super::*;

// A deferred wake can run on a consumer returning an already-claimed value.
// Even a panicking callback or panic-payload destructor cannot revoke the claim.
pub(super) fn notify_safely(callback: impl FnOnce()) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback)) {
        if let Err(secondary) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(payload)))
        {
            std::mem::forget(secondary);
        }
    }
}

/// Receiver notifications retained by [`Sender::try_send_deferred`].
///
/// Dropping this value delivers the notifications. Keep it alive until any
/// enclosing admission lock has been released. The common case of one receiver
/// reuses its existing registration allocation; only multiple waiters allocate
/// an additional list.
#[must_use = "release application locks before delivering deferred receiver wakes"]
pub struct DeferredSendWakes<T> {
    first: Option<Arc<Hook<T, dyn Signal>>>,
    rest: Vec<Arc<Hook<T, dyn Signal>>>,
    pending_senders: bool,
}

impl<T> DeferredSendWakes<T> {
    pub(crate) fn new() -> Self {
        Self {
            first: None,
            rest: Vec::new(),
            pending_senders: false,
        }
    }

    // A receiver already took responsibility for these offers. Its result may
    // own an unrelated value from the head of a full queue.
    pub(crate) fn push_pending_sender(&mut self, hook: Arc<Hook<T, dyn Signal>>) {
        self.pending_senders = true;
        self.push(hook);
    }

    pub(crate) fn push(&mut self, hook: Arc<Hook<T, dyn Signal>>) {
        hook.signal().prepare();
        if self.first.is_none() {
            self.first = Some(hook);
        } else {
            self.rest.push(hook);
        }
    }
}

impl<T> Drop for DeferredSendWakes<T> {
    fn drop(&mut self) {
        let mut failure = None;
        for hook in self.first.take().into_iter().chain(self.rest.drain(..)) {
            let wake = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                hook.signal().fire();
            }));
            // A cancelled future may leave this guard as the final owner of
            // a user waker. Isolate its destructor separately, after any wake
            // panic has been caught, so it cannot skip sibling notifications.
            let disposal = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(hook)));
            for outcome in [wake, disposal] {
                if let Err(payload) = outcome {
                    if failure.is_none() {
                        failure = Some(payload);
                    } else {
                        // A user panic payload may itself panic on drop.
                        std::mem::forget(payload);
                    }
                }
            }
        }
        if let Some(payload) = failure {
            if self.pending_senders {
                notify_safely(|| drop(payload));
            } else if std::thread::panicking() {
                std::mem::forget(payload);
            } else {
                std::panic::resume_unwind(payload);
            }
        }
    }
}

impl<T> Chan<T> {
    pub(super) fn try_deliver(
        &mut self,
        msg: T,
        wakes: &mut DeferredSendWakes<T>,
    ) -> Result<(), T> {
        if !self.waiting.is_empty() {
            self.deliver(msg, wakes);
        } else if self
            .sending
            .as_ref()
            .map(|(cap, _)| self.queue.len() < *cap)
            .unwrap_or(true)
        {
            self.queue.push_back(msg);
        } else {
            return Err(msg);
        }
        Ok(())
    }
}

impl<T> Sender<T> {
    /// Try to commit a message, returning receiver wakes for later delivery.
    ///
    /// Queue insertion or synchronous receiver handoff finishes before return.
    /// No receiver waker runs until the returned notification guard is dropped.
    /// This lets callers release their own admission lock before a receiver
    /// callback reenters channel lifecycle operations. Full/disconnected errors
    /// retain the original message and have no associated receiver wakes.
    pub fn try_send_deferred(&self, msg: T) -> (Result<(), TrySendError<T>>, DeferredSendWakes<T>) {
        let mut wakes = DeferredSendWakes::new();
        let result = {
            let mut chan = wait_lock(&self.shared.chan);
            if self.shared.is_disconnected() {
                Err(TrySendError::Disconnected(msg))
            } else {
                chan.try_deliver(msg, &mut wakes)
                    .map_err(TrySendError::Full)
            }
        };
        (result, wakes)
    }
}

impl<T> crate::Receiver<T> {
    /// Disconnect the channel, returning notifications for delivery outside
    /// caller-owned locks. Queued values remain available to receive or drain;
    /// pending sends retain their unsent values and report disconnection.
    ///
    /// All endpoints observe disconnection before this method returns. Dropping
    /// the guard notifies existing waiters. Repeated calls return an empty guard.
    pub fn disconnect_deferred(&self) -> DeferredSendWakes<T> {
        self.shared.disconnect_deferred()
    }
}
