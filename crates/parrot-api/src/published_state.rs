// SPDX-License-Identifier: AGPL-3.0-only
//! An application-owned, bounded UTF-8 projection for read-only inspection.
use std::sync::{Arc, Mutex, Weak};
use uuid::Uuid;

/// The actor owns this publisher. Dropping it revokes all readers, including
/// readers kept through a restart at the same application path.
pub struct StatePublisher {
    id: Uuid,
    value: Arc<Mutex<Option<Arc<str>>>>,
}

/// A read capability for exactly one publisher. It cannot invoke the actor.
#[derive(Clone)]
pub struct StateView {
    id: Uuid,
    value: Weak<Mutex<Option<Arc<str>>>>,
}

impl StatePublisher {
    pub const MAX_BYTES: usize = 1024;

    pub fn new(initial: &str) -> Result<Self, &'static str> {
        Ok(Self {
            id: Uuid::new_v4(),
            value: Arc::new(Mutex::new(Some(Self::bounded(initial)?))),
        })
    }

    fn bounded(text: &str) -> Result<Arc<str>, &'static str> {
        if text.len() > Self::MAX_BYTES {
            return Err("published state exceeds 1024 UTF-8 bytes");
        }
        Ok(Arc::from(text))
    }

    /// Publish the complete new value; an oversized update preserves the old value.
    pub fn publish(&self, text: &str) -> Result<(), &'static str> {
        let value = Self::bounded(text)?;
        *self.value.lock().unwrap() = Some(value);
        Ok(())
    }

    pub fn view(&self) -> StateView {
        StateView {
            id: self.id,
            value: Arc::downgrade(&self.value),
        }
    }
}

impl Drop for StatePublisher {
    fn drop(&mut self) {
        self.value.lock().unwrap().take();
    }
}

impl StateView {
    pub fn id(&self) -> Uuid {
        self.id
    }

    /// Return the last publication, or None after the owner retires.
    pub fn read(&self) -> Option<Arc<str>> {
        self.value.upgrade()?.lock().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_limit_counts_utf8_bytes_and_rejection_preserves_the_last_value() {
        let max = "é".repeat(StatePublisher::MAX_BYTES / 2);
        let oversized = format!("{max}a");
        assert!(StatePublisher::new(&oversized).is_err());
        let publisher = StatePublisher::new("").unwrap();
        let reader = publisher.view();
        publisher.publish(&max).unwrap();
        assert!(publisher.publish(&oversized).is_err());
        assert_eq!(reader.read().as_deref(), Some(max.as_str()));
    }

    #[test]
    fn retired_readers_never_follow_a_replacement_publisher() {
        let publisher = StatePublisher::new("first").unwrap();
        let reader = publisher.view();
        let copy = reader.clone();
        drop(publisher);
        let next = StatePublisher::new("replacement").unwrap();
        assert_ne!(copy.id(), next.view().id());
        assert!(reader.read().is_none());
        assert!(copy.read().is_none());
        assert_eq!(next.view().read().as_deref(), Some("replacement"));
    }
}
