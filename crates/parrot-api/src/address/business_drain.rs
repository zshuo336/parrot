// SPDX-License-Identifier: AGPL-3.0-only
use crate::{errors::ActorError, types::ActorResult};
use std::sync::Arc;
use tokio::sync::watch;

#[derive(Debug, Default)]
struct State {
    sealed: bool,
    active: usize,
    unknown: bool,
}

/// Business admission and worker receipts for one custom actor lifetime.
/// Use a fresh handle per independent instance. Every alias and owned worker
/// must participate, including work that outlives a caller's timeout.
#[derive(Clone, Debug)]
pub struct BusinessDrain(Arc<watch::Sender<State>>);

impl Default for BusinessDrain {
    fn default() -> Self {
        Self(Arc::new(watch::channel(State::default()).0))
    }
}

impl BusinessDrain {
    /// Admit before publishing work. Move the receipt into the queue alongside
    /// the message, and complete it in the worker after processing.
    pub fn admit(&self) -> ActorResult<BusinessReceipt> {
        if self.0.send_if_modified(|state| {
            if state.sealed {
                return false;
            }
            state.active += 1;
            true
        }) {
            Ok(BusinessReceipt(Some(self.clone())))
        } else {
            Err(ActorError::Stopped)
        }
    }

    /// Irreversibly reject further admissions on this lifetime.
    pub fn seal(&self) {
        self.0.send_modify(|state| state.sealed = true);
    }

    /// Wait for the sealed lifetime's accepted work, including queued tells.
    /// An abandoned receipt makes the outcome unknown across retries.
    pub async fn wait(&self) -> ActorResult<()> {
        let mut updates = self.0.subscribe();
        let state = updates
            .wait_for(|state| state.sealed && (state.unknown || state.active == 0))
            .await
            .expect("drain owner retains sender");
        if state.unknown {
            Err(ActorError::InternalError(
                "worker completion is unknown".into(),
            ))
        } else {
            Ok(())
        }
    }

    fn finish(&self, unknown: bool) {
        self.0.send_modify(|state| {
            state.active -= 1;
            state.unknown |= unknown;
        });
    }
}

/// A worker-owned receipt. Complete on terminal handling (including business
/// errors), or on proven rejection before publication. Dropping an unresolved
/// receipt reports uncertainty, including unwinding or worker cancellation.
#[derive(Debug)]
#[must_use]
pub struct BusinessReceipt(Option<BusinessDrain>);

impl BusinessReceipt {
    pub fn complete(mut self) {
        self.0.take().expect("owned receipt").finish(false);
    }
}

impl Drop for BusinessReceipt {
    fn drop(&mut self) {
        if let Some(drain) = self.0.take() {
            drain.finish(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn abandoned_worker_receipt_fails_all_waiters_and_retries() {
        let drain = BusinessDrain::default();
        let abandoned = drain.admit().unwrap();
        let finished = drain.admit().unwrap();
        drain.seal();
        assert!(matches!(drain.admit(), Err(ActorError::Stopped)));
        let mut waiting = Box::pin(drain.wait());
        assert!(futures::poll!(&mut waiting).is_pending());
        finished.complete();
        assert!(futures::poll!(&mut waiting).is_pending());
        drop(abandoned);
        assert!(waiting.await.is_err());
        assert!(drain.wait().await.is_err());
        let next = BusinessDrain::default();
        next.admit().unwrap().complete();
        next.seal();
        next.wait().await.unwrap();
    }
}
