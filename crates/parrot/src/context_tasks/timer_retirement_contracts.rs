// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use std::{cell::Cell, marker::PhantomPinned, ptr};

// Observe the actual task ticket from inside a pinned future and its destructor.
struct Probe {
    state: Arc<State>,
    id: Uuid,
    address: Cell<Option<usize>>,
    events: Arc<Mutex<Vec<&'static str>>>,
    _pin: PhantomPinned,
}

impl Future for Probe {
    type Output = ActorResult<()>;

    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
        let status = self
            .state
            .status
            .try_lock()
            .expect("poll outside registry lock");
        assert!(status.scheduled.contains_key(&self.id));
        assert_eq!(status.active, 1);
        let address = ptr::from_ref(self.as_ref().get_ref()).addr();
        self.events.lock().unwrap().push("poll");
        match self.address.replace(Some(address)) {
            None => Poll::Pending,
            Some(first) => {
                assert_eq!(address, first);
                Poll::Ready(Ok(()))
            }
        }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let status = self
            .state
            .status
            .try_lock()
            .expect("dispose outside registry lock");
        assert!(
            !status.scheduled.contains_key(&self.id),
            "timer still registered at disposal"
        );
        assert_eq!(
            status.active, 1,
            "generation released the ticket before disposal"
        );
        if let Some(first) = self.address.get() {
            assert_eq!(first, ptr::from_ref(self).addr());
        }
        self.events.lock().unwrap().push("drop");
    }
}

#[test]
fn pinned_timer_owner_retires_registration_before_disposal() {
    #[derive(Clone, Copy)]
    enum Exit {
        Unpolled,
        Abandon,
        Close,
        Ready,
    }
    for exit in [Exit::Unpolled, Exit::Abandon, Exit::Close, Exit::Ready] {
        let owner = ContextTasks::new(1);
        let id = Uuid::from_u128(7);
        let events = Arc::new(Mutex::new(Vec::new()));
        let probe = Probe {
            state: owner.state.clone(),
            id,
            address: Cell::new(None),
            events: events.clone(),
            _pin: PhantomPinned,
        };
        let kind = TaskKind::Schedule(id, Arc::default());
        let mut task = owner
            .register_owned(probe, kind, "context.schedule.once")
            .unwrap();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        if !matches!(exit, Exit::Unpolled) {
            assert!(Pin::new(&mut task).poll(&mut cx).is_pending());
        }
        // Move the outer task after suspension. Its inner !Unpin future must stay put.
        let mut moved = Box::new(task);
        if matches!(exit, Exit::Close) {
            owner.close();
        }
        if matches!(exit, Exit::Ready | Exit::Close) {
            assert!(matches!(
                Pin::new(&mut *moved).poll(&mut cx),
                Poll::Ready(Ok(()))
            ));
            assert_eq!(events.lock().unwrap().last(), Some(&"drop"));
        }
        drop(moved);
        futures::executor::block_on(owner.join()).unwrap();
        let expected: &[&str] = match exit {
            Exit::Unpolled => &["drop"],
            Exit::Abandon | Exit::Close => &["poll", "drop"],
            Exit::Ready => &["poll", "poll", "drop"],
        };
        assert_eq!(events.lock().unwrap().as_slice(), expected);
    }
}
