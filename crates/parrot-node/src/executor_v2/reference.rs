//! Shared ownership without invoking user clone_boxed, with one final-drop boundary.
use parrot_api::address::ActorRef;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub(super) struct ReferenceOwner {
    pub(super) forwarding: parrot_remote::component_instance::WireDrain,
    targets_closed: AtomicBool,
    pub(super) root_watch: Option<uuid::Uuid>,
    business_drain: Result<Option<parrot_api::address::BusinessDrain>, ()>,
    path: String,
    value: Option<Arc<dyn ActorRef>>,
    drain_barrier: AtomicBool,
}
impl ReferenceOwner {
    pub(super) fn new(path: String, value: Arc<dyn ActorRef>) -> Arc<Self> {
        // Application references may implement this callback. Obtain the
        // capability before publishing the owner or taking its records lock.
        let root_watch = call_catching(|| value.death_watch().map(|watch| watch.id()))
            .ok()
            .flatten();
        let business_drain = call_catching(|| value.business_drain());
        Arc::new(Self {
            root_watch,
            business_drain,
            forwarding: Default::default(),
            targets_closed: AtomicBool::new(false),
            path,
            value: Some(value),
            drain_barrier: AtomicBool::new(false),
        })
    }
    pub(super) fn custom_drain(
        &self,
    ) -> Result<Option<&parrot_api::address::BusinessDrain>, String> {
        self.business_drain
            .as_ref()
            .map(Option::as_ref)
            .map_err(|_| format!("business drain capability panicked for {}", self.path))
    }
    pub(super) fn record_drain_barrier(&self) {
        self.drain_barrier.store(true, Ordering::Release);
    }
    pub(super) fn close_admission(&self) {
        self.targets_closed.store(true, Ordering::Release);
        self.forwarding.close();
    }
    pub(super) fn targets_closed(&self) -> bool {
        self.targets_closed.load(Ordering::Acquire)
    }
    pub(super) fn passed_drain_barrier(&self) -> bool {
        self.drain_barrier.load(Ordering::Acquire)
    }
    pub(super) fn shared(&self) -> parrot_api::types::BoxedActorRef {
        parrot_app::host::shared_actor_ref(
            self.value.as_ref().expect("owned Node reference").clone(),
        )
    }
    pub(super) fn retired_after_barrier(&self) -> bool {
        self.passed_drain_barrier()
            && matches!(
                self.retirement_status(),
                parrot_api::address::RetirementStatus::Retired(_)
            )
    }
    // Report disposal when this operation holds the final snapshot. Concurrent
    // status snapshots may keep the reference alive; their final Drop logs any
    // later failure without delaying an already confirmed actor retirement.
    pub(super) fn release(owner: Arc<Self>) -> bool {
        match Arc::try_unwrap(owner) {
            Ok(mut owner) => drop_catching(owner.value.take()),
            Err(_) => true,
        }
    }
}
impl std::ops::Deref for ReferenceOwner {
    type Target = dyn ActorRef;
    fn deref(&self) -> &Self::Target {
        self.value.as_deref().expect("owned Node reference")
    }
}
impl Drop for ReferenceOwner {
    fn drop(&mut self) {
        if !drop_catching(self.value.take()) {
            let _ = call_catching(|| {
                tracing::warn!(path = %self.path, "Node reference destructor panicked");
            });
        }
    }
}

pub(super) fn drop_catching<T>(value: T) -> bool {
    call_catching(|| drop(value)).is_ok()
}

pub(super) fn call_catching<T>(operation: impl FnOnce() -> T) -> Result<T, ()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation)).map_err(|payload| {
        // Bound even a throwing panic_any payload. Never forget the actor
        // reference itself; only a second throwing payload is leaked.
        if let Err(nested) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(payload)))
        {
            std::mem::forget(nested);
        }
    })
}
