use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::Notify;

use crate::owned_payload::notification;
use crate::thread::mailbox::Mailbox;
use parrot_api::runtime::LoadBalancingStrategy;

#[cfg(test)]
#[path = "queue/work_stealing_contracts.rs"]
mod work_stealing_contracts;

type ReadyMailbox = Arc<dyn Mailbox>;

/// High-priority ready work is selected before normal work. Central selection
/// preserves admission order within a lane, including deferred registrations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Lane {
    High,
    Normal,
}

#[derive(PartialEq, Eq)]
pub(crate) enum WakeAdmission {
    Detached,
    Coalesced,
    Queued,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Admission {
    lane: Lane,
    ticket: u128,
    worker: Option<usize>,
}
struct Entry {
    mailbox: ReadyMailbox,
    admission: Admission,
}
struct Registration {
    awaiting_first_turn: bool,
    mailbox: Weak<dyn Mailbox>,
    // Fixed per-actor readiness state, never one allocation per wake/message.
    // ScheduleState retains ownership until a worker actually takes this work.
    deferred: Option<Admission>,
}
const LOCAL_PREFERENCE_TURNS: u8 = 4;

#[derive(Default)]
struct State {
    normal: VecDeque<Entry>,
    high: VecDeque<Entry>,
    local: Vec<VecDeque<Entry>>,
    local_capacity: usize,
    normal_turns: Vec<u8>,
    resident: usize,
    local_pops: u64,
    steals: u64,
    registered: HashMap<usize, Registration>,
    deferred_count: usize,
    next_ticket: u128,
    closed: bool,
}
impl State {
    fn len(&self) -> usize {
        self.resident
    }
    fn admission(&mut self, lane: Lane, worker: Option<usize>) -> Admission {
        let admission = Admission {
            lane,
            ticket: self.next_ticket,
            worker: worker.filter(|&worker| worker < self.local.len()),
        };
        self.next_ticket += 1;
        admission
    }
    fn append(&mut self, entry: Entry) {
        self.resident += 1;
        match entry.admission.lane {
            Lane::High => self.high.push_back(entry),
            Lane::Normal => match entry.admission.worker {
                Some(worker) if self.local[worker].len() < self.local_capacity => {
                    self.local[worker].push_back(entry)
                }
                _ => self.normal.push_back(entry),
            },
        }
    }
    fn oldest_resident(&self, worker: Option<usize>) -> Option<(Source, Admission)> {
        if let Some(entry) = self.high.front() {
            return Some((Source::High, entry.admission));
        }
        if let Some(id) = worker
            && let Some(entry) = self.local.get(id).and_then(|queue| queue.front())
            && self.normal_turns[id] < LOCAL_PREFERENCE_TURNS
        {
            let local = (Source::Local(id), entry.admission);
            return Some(
                self.normal
                    .front()
                    .map(|entry| (Source::Global, entry.admission))
                    .filter(|(_, admission)| *admission < local.1)
                    .unwrap_or(local),
            );
        }
        self.normal
            .front()
            .map(|entry| (Source::Global, entry.admission))
            .into_iter()
            .chain(self.local.iter().enumerate().filter_map(|(id, queue)| {
                queue
                    .front()
                    .map(|entry| (Source::Local(id), entry.admission))
            }))
            .min_by_key(|(_, admission)| *admission)
    }
    fn take_resident(&mut self, source: Source, worker: Option<usize>) -> Entry {
        self.resident -= 1;
        match source {
            Source::High => self.high.pop_front().unwrap(),
            Source::Global => self.normal.pop_front().unwrap(),
            Source::Local(owner) => {
                if let Some(worker) = worker {
                    if worker == owner {
                        self.local_pops = self.local_pops.saturating_add(1);
                    } else {
                        self.steals = self.steals.saturating_add(1);
                    }
                }
                self.local[owner].pop_front().unwrap()
            }
        }
    }
    fn oldest_deferred(&self) -> Option<(usize, Admission)> {
        if self.deferred_count == 0 {
            return None;
        }
        self.registered
            .iter()
            .filter_map(|(&id, entry)| entry.deferred.map(|admission| (id, admission)))
            .min_by_key(|(_, admission)| *admission)
    }
    fn take_deferred(&mut self, id: usize) -> Option<Entry> {
        let registration = self.registered.get_mut(&id)?;
        let admission = registration.deferred.take()?;
        self.deferred_count -= 1;
        match registration.mailbox.upgrade() {
            Some(mailbox) => Some(Entry { mailbox, admission }),
            None => {
                self.registered.remove(&id);
                None
            }
        }
    }
    fn refill(&mut self, capacity: usize) {
        while self.len() < capacity {
            let Some((id, _)) = self.oldest_deferred() else {
                break;
            };
            if let Some(entry) = self.take_deferred(id) {
                self.append(entry);
            }
        }
    }
}
#[derive(Clone, Copy)]
enum Source {
    High,
    Global,
    Local(usize),
}
fn identity(mailbox: &ReadyMailbox) -> usize {
    Arc::as_ptr(mailbox) as *const () as usize
}

/// A bounded ready queue shared by high and normal priority lanes.
///
/// `push`/`push_with_lane` are nonblocking admission operations and return the
/// mailbox unchanged when full. They never allocate an overflow queue or task.
/// The shared scheduler registers actors separately: when ready admission is
/// full, a coalesced readiness marker stays in that actor's registration. Workers
/// select the oldest such marker when draining, preserving accepted wakeups and
/// allowing more actors than queue slots. Mailbox capacities continue to apply
/// backpressure to message producers. Deferred actor count is exposed separately.
///
/// An uncontended admission/pop is O(1). Saturation scans the actor registrations
/// for the oldest eligible deferred actor; this deliberately favors bounded
/// memory and correct progress over an unbounded overflow worklist.
/// All lane/capacity decisions share one lock. User mailbox operations and
/// mailbox destruction are performed outside it.
pub struct SchedulingQueue {
    state: Mutex<State>,
    notify: Arc<Notify>,
    max_capacity: usize,
    worker_strategy: LoadBalancingStrategy,
}
impl fmt::Debug for SchedulingQueue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.lock().unwrap();
        f.debug_struct("SchedulingQueue")
            .field("max_capacity", &self.max_capacity)
            .field("normal_len", &state.normal.len())
            .field(
                "local_len",
                &state.local.iter().map(VecDeque::len).sum::<usize>(),
            )
            .field("high_len", &state.high.len())
            .field("deferred", &state.deferred_count)
            .finish()
    }
}
impl SchedulingQueue {
    /// Construct a queue with a strictly positive capacity, shared by both lanes.
    /// Panics for zero, like bounded channel constructors. File configuration
    /// rejects zero during validation before constructing a scheduler.
    pub fn new(max_capacity: usize) -> Self {
        Self::with_workers(max_capacity, 0)
    }
    pub(crate) fn with_workers(max_capacity: usize, workers: usize) -> Self {
        Self::with_workers_and_strategy(max_capacity, workers, LoadBalancingStrategy::RoundRobin)
    }

    /// Construct a queue with an explicit worker admission strategy. Local
    /// queues are used by the caller when it wants non-default placement;
    /// `RoundRobin` preserves the historical central FIFO when `workers == 0`.
    pub(crate) fn with_workers_and_strategy(
        max_capacity: usize,
        workers: usize,
        worker_strategy: LoadBalancingStrategy,
    ) -> Self {
        assert!(
            max_capacity > 0,
            "scheduling queue capacity must be positive"
        );
        Self {
            state: Mutex::new(State {
                local: (0..workers).map(|_| VecDeque::new()).collect(),
                normal_turns: vec![0; workers],
                // Bound retained local backing storage by capacity + workers,
                // rather than allowing every local queue to retain the full cap.
                local_capacity: if workers == 0 {
                    0
                } else {
                    max_capacity.div_ceil(workers)
                },
                ..State::default()
            }),
            notify: Arc::new(Notify::new()),
            max_capacity,
            worker_strategy,
        }
    }

    fn choose_worker(&self, state: &mut State) -> Option<usize> {
        if state.local.is_empty() {
            return None;
        }
        let workers = state.local.len();
        let worker = match self.worker_strategy {
            // RoundRobin is the historical central FIFO mode. Worker-local
            // placement is supplied explicitly by work-stealing workers;
            // generic admissions remain global so requeues cannot overtake
            // older injected work.
            LoadBalancingStrategy::RoundRobin => return None,
            LoadBalancingStrategy::Random => fastrand::usize(..workers),
            LoadBalancingStrategy::LeastLoaded => state
                .local
                .iter()
                .enumerate()
                .min_by_key(|(worker, queue)| (queue.len(), *worker))
                .map(|(worker, _)| worker)
                .unwrap_or(0),
        };
        Some(worker)
    }
    /// Nonblocking normal-lane admission. Err returns ownership when full/closed.
    pub fn push(&self, mailbox: ReadyMailbox) -> Result<(), ReadyMailbox> {
        self.push_with_lane(mailbox, Lane::Normal)
    }
    /// Both lanes share the same capacity. Failed admission leaves the caller
    /// responsible for the mailbox; no wakeup or scheduling ownership is lost.
    pub fn push_with_lane(&self, mailbox: ReadyMailbox, lane: Lane) -> Result<(), ReadyMailbox> {
        let mut state = self.state.lock().unwrap();
        state.refill(self.max_capacity);
        if state.closed || state.len() >= self.max_capacity {
            return Err(mailbox);
        }
        let worker = if matches!(lane, Lane::Normal) {
            self.choose_worker(&mut state)
        } else {
            None
        };
        let admission = state.admission(lane, worker);
        state.append(Entry { mailbox, admission });
        drop(state);
        notification::one(&self.notify);
        Ok(())
    }
    pub(crate) fn register(&self, mailbox: &ReadyMailbox) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.closed || state.registered.contains_key(&identity(mailbox)) {
            return false;
        }
        state.registered.insert(
            identity(mailbox),
            Registration {
                awaiting_first_turn: true,
                mailbox: Arc::downgrade(mailbox),
                deferred: None,
            },
        );
        true
    }

    /// Retire a cancelled or failed worker. Return true when a pending wake
    /// must be handed to the mailbox's current hook in another queue.
    pub(crate) fn release_worker_turn(&self, mailbox: &ReadyMailbox) -> bool {
        let schedule = mailbox.schedule_state();
        if !schedule.release_pending_wake() {
            return false;
        }
        let mut state = self.state.lock().unwrap();
        let Some(registration) = state.registered.get(&identity(mailbox)) else {
            return true;
        };
        // A replacement's initial wake can coalesce against its predecessor,
        // even when both registrations use this pool. Its first turn is due.
        if registration.awaiting_first_turn && schedule.try_enqueue() {
            self.admit(&mut state, mailbox, Lane::Normal, None);
            drop(state);
            notification::one(&self.notify);
        }
        false
    }

    /// Called only by a holder of the mailbox's scheduling ownership. Full
    /// queues retain that ownership in one fixed readiness marker per actor.
    #[cfg(test)]
    pub(crate) fn enqueue_registered(&self, mailbox: ReadyMailbox, lane: Lane) -> bool {
        self.enqueue_on_worker(mailbox, lane, None)
    }
    pub(crate) fn enqueue_on_worker(
        &self,
        mailbox: ReadyMailbox,
        lane: Lane,
        worker: Option<usize>,
    ) -> bool {
        let schedule = mailbox.schedule_state();
        let mut state = self.state.lock().unwrap();
        let id = identity(&mailbox);
        if state.closed || !state.registered.contains_key(&id) {
            // Release before a concurrent re-registration can publish new work.
            // The trait access happened above, outside the queue lock.
            schedule.force_release();
            return false;
        }
        self.admit(&mut state, &mailbox, lane, worker);
        drop(state);
        notification::one(&self.notify);
        true
    }

    /// Acquire the mailbox slot only while this queue still owns a registration.
    /// A producer can be holding an old hook snapshot across a move to another pool.
    pub(crate) fn wake_registered(&self, mailbox: &ReadyMailbox, lane: Lane) -> WakeAdmission {
        let schedule = mailbox.schedule_state();
        let mut state = self.state.lock().unwrap();
        if state.closed || !state.registered.contains_key(&identity(mailbox)) {
            return WakeAdmission::Detached;
        }
        if !schedule.try_enqueue() {
            return WakeAdmission::Coalesced;
        }
        self.admit(&mut state, mailbox, lane, None);
        drop(state);
        notification::one(&self.notify);
        WakeAdmission::Queued
    }

    fn admit(&self, state: &mut State, mailbox: &ReadyMailbox, lane: Lane, worker: Option<usize>) {
        let id = identity(mailbox);
        let registration = state.registered.get_mut(&id).unwrap();
        registration.awaiting_first_turn = false;
        if let Some(deferred) = &mut registration.deferred {
            deferred.lane = deferred.lane.min(lane);
        } else {
            state.refill(self.max_capacity);
            let worker = worker.or_else(|| {
                if matches!(lane, Lane::Normal) {
                    self.choose_worker(state)
                } else {
                    None
                }
            });
            let admission = state.admission(lane, worker);
            if state.len() < self.max_capacity {
                state.append(Entry {
                    mailbox: mailbox.clone(),
                    admission,
                });
            } else {
                state.registered.get_mut(&id).unwrap().deferred = Some(admission);
                state.deferred_count += 1;
            }
        }
    }
    pub(crate) fn unregister(&self, mailbox: &ReadyMailbox) {
        let id = identity(mailbox);
        let schedule = mailbox.schedule_state();
        let mut state = self.state.lock().unwrap();
        let was_deferred = state
            .registered
            .remove(&id)
            .is_some_and(|entry| entry.deferred.is_some());
        if was_deferred {
            state.deferred_count -= 1;
        }
        let mut removed = Vec::new();
        let State {
            normal,
            high,
            local,
            ..
        } = &mut *state;
        for lane in [normal, high].into_iter().chain(local.iter_mut()) {
            let mut retained = VecDeque::new();
            for entry in lane.drain(..) {
                if identity(&entry.mailbox) == id {
                    removed.push(entry);
                } else {
                    retained.push_back(entry);
                }
            }
            *lane = retained;
        }
        state.resident -= removed.len();
        if was_deferred || !removed.is_empty() {
            // No worker owns this ready admission. It may be registered again.
            // A running mailbox keeps ownership until its worker releases it.
            schedule.force_release();
        }
        state.refill(self.max_capacity);
        drop(state);
        drop(removed);
        notification::one(&self.notify);
    }
    /// Atomically close admission and transfer ready ownership without invoking
    /// user mailbox methods or destructors under the queue lock.
    pub(crate) fn close_and_take(&self) -> Vec<ReadyMailbox> {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        let registrations = std::mem::take(&mut state.registered);
        state.deferred_count = 0;
        let normal = std::mem::take(&mut state.normal);
        let high = std::mem::take(&mut state.high);
        let local = std::mem::take(&mut state.local);
        state.resident = 0;
        drop(state);
        let mut mailboxes: Vec<_> = normal
            .into_iter()
            .chain(high)
            .chain(local.into_iter().flatten())
            .map(|e| e.mailbox)
            .collect();
        for registration in registrations.into_values() {
            if registration.deferred.is_some()
                && let Some(mailbox) = registration.mailbox.upgrade()
            {
                mailboxes.push(mailbox);
            }
        }
        notification::all(&self.notify);
        mailboxes
    }
    #[cfg(test)]
    pub(crate) fn close(&self) {
        for mailbox in self.close_and_take() {
            mailbox.schedule_state().force_release();
        }
    }
    /// Pop the oldest high-priority admission, otherwise the oldest normal one.
    /// Deferred high work may precede a full normal lane without exceeding capacity.
    pub fn try_pop(&self) -> Option<ReadyMailbox> {
        self.pop_for(None)
    }
    pub(crate) fn try_pop_for_worker(&self, worker: usize) -> Option<ReadyMailbox> {
        self.pop_for(Some(worker))
    }
    fn pop_for(&self, worker: Option<usize>) -> Option<ReadyMailbox> {
        let mut state = self.state.lock().unwrap();
        loop {
            let resident = state.oldest_resident(worker);
            let front = resident.map(|(_, admission)| admission);
            let deferred = state.oldest_deferred();
            let entry = if let Some((id, _)) =
                deferred.filter(|(_, admission)| front.is_none_or(|front| *admission < front))
            {
                let Some(entry) = state.take_deferred(id) else {
                    continue;
                };
                entry
            } else {
                state.take_resident(resident?.0, worker)
            };
            // Every normal turn advances the deadline to compare all queues.
            // Intervening global injections and high-priority work must not
            // let a busy worker indefinitely skip an older peer entry.
            if entry.admission.lane == Lane::Normal
                && let Some(turns) = worker.and_then(|id| state.normal_turns.get_mut(id))
            {
                *turns = (*turns + 1) % (LOCAL_PREFERENCE_TURNS + 1);
            }
            state.refill(self.max_capacity);
            return Some(entry.mailbox);
        }
    }
    pub async fn pop(&self) -> ReadyMailbox {
        loop {
            // Register before inspecting the queue, including with multiple
            // concurrent consumers (Notify stores only one unclaimed permit).
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(mailbox) = self.try_pop() {
                return mailbox;
            }
            notification::observe(notified).await;
        }
    }
    pub fn len(&self) -> usize {
        self.state.lock().unwrap().len()
    }
    pub fn high_len(&self) -> usize {
        self.state.lock().unwrap().high.len()
    }
    pub fn normal_len(&self) -> usize {
        let state = self.state.lock().unwrap();
        state.resident - state.high.len()
    }
    pub(crate) fn local_len(&self) -> usize {
        self.state
            .lock()
            .unwrap()
            .local
            .iter()
            .map(VecDeque::len)
            .sum()
    }

    #[cfg(test)]
    fn local_lengths(&self) -> Vec<usize> {
        self.state
            .lock()
            .unwrap()
            .local
            .iter()
            .map(VecDeque::len)
            .collect()
    }
    pub(crate) fn local_pops(&self) -> u64 {
        self.state.lock().unwrap().local_pops
    }
    pub(crate) fn steals(&self) -> u64 {
        self.state.lock().unwrap().steals
    }
    pub fn deferred_len(&self) -> usize {
        self.state.lock().unwrap().deferred_count
    }
    pub fn capacity(&self) -> usize {
        self.max_capacity
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn notify_handle(&self) -> Arc<Notify> {
        self.notify.clone()
    }
    /// Shared access uses the same bounded admission API; raw lane mutation
    /// would bypass capacity checks and worker notifications.
    pub fn queue_handle(self: &Arc<Self>) -> Arc<Self> {
        self.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::mailbox::mpsc::MpscMailbox;
    use parrot_api::address::ActorPath;

    fn make_mailbox(name: &str) -> Arc<dyn Mailbox> {
        Arc::new(MpscMailbox::new(4, ActorPath::placeholder(name)))
    }

    #[test]
    fn detached_queue_cannot_claim_or_release_the_new_owners_slot() {
        let old = SchedulingQueue::new(1);
        let new = SchedulingQueue::new(1);
        let mailbox = make_mailbox("/handoff");
        assert!(old.register(&mailbox));
        old.unregister(&mailbox);
        assert!(new.register(&mailbox));
        assert!(old.wake_registered(&mailbox, Lane::Normal) == WakeAdmission::Detached);
        assert!(new.wake_registered(&mailbox, Lane::Normal) == WakeAdmission::Queued);
        assert!(old.wake_registered(&mailbox, Lane::Normal) == WakeAdmission::Detached);
        assert!(new.wake_registered(&mailbox, Lane::Normal) == WakeAdmission::Coalesced);
        assert!(old.is_empty());
        assert_eq!(new.len(), 1);
        new.unregister(&mailbox);
        assert!(mailbox.schedule_state().try_enqueue());
        mailbox.schedule_state().force_release();
    }

    #[test]
    fn explicit_worker_strategies_assign_ready_entries_to_local_workers() {
        for strategy in [
            LoadBalancingStrategy::RoundRobin,
            LoadBalancingStrategy::Random,
            LoadBalancingStrategy::LeastLoaded,
        ] {
            let queue = SchedulingQueue::with_workers_and_strategy(8, 3, strategy.clone());
            let mailboxes: Vec<_> = (0..6)
                .map(|index| make_mailbox(&format!("strategy/{index}")))
                .collect();
            for mailbox in &mailboxes {
                assert!(queue.register(mailbox));
                assert!(queue.enqueue_registered(mailbox.clone(), Lane::Normal));
            }
            let lengths = queue.local_lengths();
            assert_eq!(queue.len(), 6);
            match strategy {
                LoadBalancingStrategy::RoundRobin => {
                    assert_eq!(lengths, vec![0, 0, 0]);
                    assert_eq!(queue.normal_len(), 6);
                }
                LoadBalancingStrategy::LeastLoaded => {
                    assert_eq!(lengths.iter().sum::<usize>(), 6);
                    assert_eq!(lengths, vec![2, 2, 2]);
                }
                LoadBalancingStrategy::Random => {
                    assert!(lengths.iter().sum::<usize>() <= 6);
                    assert!(lengths.iter().any(|length| *length > 0));
                }
            }
            queue.close();
        }
    }

    #[test]
    fn test_new_queue_starts_empty() {
        let queue = SchedulingQueue::new(16);
        assert!(queue.is_empty());
        assert_eq!(queue.len(), 0);
        assert_eq!(queue.high_len(), 0);
        assert_eq!(queue.normal_len(), 0);
        assert!(queue.try_pop().is_none());
    }

    #[test]
    fn test_push_then_try_pop_fifo() {
        let queue = SchedulingQueue::new(16);
        let m1 = make_mailbox("q/a");
        let m2 = make_mailbox("q/b");

        queue.push(m1).unwrap();
        queue.push(m2).unwrap();
        assert_eq!(queue.len(), 2);
        assert!(!queue.is_empty());

        // FIFO order (best-effort for concurrent queues, deterministic here
        // because pushes and pops are sequential).
        assert_eq!(queue.try_pop().unwrap().path().path, "q/a");
        assert_eq!(queue.try_pop().unwrap().path().path, "q/b");
        assert!(queue.is_empty());
    }

    // ------------------------------------------------------------------
    // M2 dual-lane scheduling
    // ------------------------------------------------------------------

    #[test]
    fn test_high_lane_jumps_over_normal_backlog() {
        let queue = SchedulingQueue::new(16);
        // Normal backlog: n1..n3
        for i in 1..=3 {
            queue.push(make_mailbox(&format!("q/n{}", i))).unwrap();
        }
        // High arrival after the backlog exists
        queue
            .push_with_lane(make_mailbox("q/h1"), Lane::High)
            .unwrap();

        // High must be popped first despite arriving last.
        assert_eq!(queue.try_pop().unwrap().path().path, "q/h1");
        // Then the normal backlog in FIFO order.
        assert_eq!(queue.try_pop().unwrap().path().path, "q/n1");
        assert_eq!(queue.try_pop().unwrap().path().path, "q/n2");
        assert_eq!(queue.try_pop().unwrap().path().path, "q/n3");
        assert!(queue.is_empty());
    }

    #[test]
    fn test_high_lane_preserves_fifo_within_lane() {
        let queue = SchedulingQueue::new(16);
        queue
            .push_with_lane(make_mailbox("q/h2"), Lane::High)
            .unwrap();
        queue
            .push_with_lane(make_mailbox("q/h1"), Lane::High)
            .unwrap();
        queue.push(make_mailbox("q/n1")).unwrap();

        assert_eq!(queue.try_pop().unwrap().path().path, "q/h2");
        assert_eq!(queue.try_pop().unwrap().path().path, "q/h1");
        assert_eq!(queue.try_pop().unwrap().path().path, "q/n1");
    }

    #[test]
    fn test_len_counts_both_lanes() {
        let queue = SchedulingQueue::new(16);
        queue.push(make_mailbox("q/n")).unwrap();
        queue
            .push_with_lane(make_mailbox("q/h"), Lane::High)
            .unwrap();
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.normal_len(), 1);
        assert_eq!(queue.high_len(), 1);
    }

    #[tokio::test]
    async fn test_async_pop_waits_until_push() {
        let queue = Arc::new(SchedulingQueue::new(16));

        // Spawn a consumer that blocks until an item appears.
        let consumer_queue = queue.clone();
        let consumer = tokio::spawn(async move {
            let mailbox = consumer_queue.pop().await;
            mailbox.path().path.clone()
        });

        // Give the consumer a moment to park, then push.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        queue.push(make_mailbox("q/late")).unwrap();

        let path = tokio::time::timeout(std::time::Duration::from_secs(2), consumer)
            .await
            .expect("consumer must wake up")
            .expect("join must succeed");
        assert_eq!(path, "q/late");
    }

    #[tokio::test]
    async fn test_async_pop_prefers_high_lane() {
        let queue = Arc::new(SchedulingQueue::new(16));
        queue.push(make_mailbox("q/n0")).unwrap(); // normal backlog exists

        let got = queue.pop().await;
        // With no high entry, normal is popped.
        assert_eq!(got.path().path, "q/n0");

        queue
            .push_with_lane(make_mailbox("q/h0"), Lane::High)
            .unwrap();
        let got = queue.pop().await;
        assert_eq!(got.path().path, "q/h0");
    }

    #[test]
    fn test_notify_handle_is_shareable() {
        let queue = SchedulingQueue::new(8);
        let notify1 = queue.notify_handle();
        let notify2 = queue.notify_handle();
        // Both handles reference the same Notify instance; use a small
        // current-thread runtime to await the notified future.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async move {
            notify1.notify_one();
            let notified = notify2.notified();
            tokio::pin!(notified);
            // The permit from notify_one is available: awaiting returns immediately.
            notified.await;
        });
    }

    #[test]
    fn test_queue_handle_shares_state() {
        let queue = Arc::new(SchedulingQueue::new(8));
        let handle = queue.queue_handle();
        handle.push(make_mailbox("q/shared")).unwrap();
        // The handle observes the same underlying queue.
        assert_eq!(queue.len(), 1);
        assert!(queue.try_pop().is_some());
    }

    #[test]
    fn test_concurrent_push_and_pop() {
        let queue = Arc::new(SchedulingQueue::new(1024));
        let producers: Vec<_> = (0..4)
            .map(|p| {
                let q = queue.clone();
                std::thread::spawn(move || {
                    for i in 0..100 {
                        q.push(make_mailbox(&format!("q/p{}/{}", p, i))).unwrap();
                    }
                })
            })
            .collect();

        for p in producers {
            p.join().unwrap();
        }
        assert_eq!(queue.len(), 400);

        let mut popped = 0;
        while queue.try_pop().is_some() {
            popped += 1;
        }
        assert_eq!(popped, 400);
    }

    #[test]
    fn test_debug_formatting() {
        let queue = SchedulingQueue::new(8);
        let repr = format!("{:?}", queue);
        assert!(repr.contains("SchedulingQueue"));
    }
    #[test]
    fn saturated_registrations_preserve_priority_fifo_and_coalesce_wakes() {
        let queue = SchedulingQueue::new(1);
        let mailboxes: Vec<_> = ["normal-1", "normal-2", "high-1", "high-2"]
            .into_iter()
            .map(make_mailbox)
            .collect();
        for (index, mailbox) in mailboxes.iter().enumerate() {
            assert!(queue.register(mailbox));
            assert!(mailbox.schedule_state().try_enqueue());
            assert!(queue.enqueue_registered(
                mailbox.clone(),
                if index < 2 { Lane::Normal } else { Lane::High }
            ));
        }
        for _ in 0..1000 {
            assert!(!mailboxes[1].schedule_state().try_enqueue());
        }
        assert_eq!(queue.len(), 1);
        assert_eq!(
            queue.deferred_len(),
            3,
            "wake storms cannot allocate more ready entries"
        );
        for expected in ["high-1", "high-2", "normal-1", "normal-2"] {
            assert_eq!(queue.try_pop().unwrap().path().path, expected);
            assert!(queue.len() <= 1);
        }
        assert!(queue.try_pop().is_none());
        assert_eq!(queue.deferred_len(), 0);
    }

    #[test]
    fn rejected_admission_returns_the_same_mailbox_and_shared_handle_cannot_bypass_capacity() {
        let queue = Arc::new(SchedulingQueue::new(1));
        queue.push(make_mailbox("occupied")).unwrap();
        let rejected = make_mailbox("rejected");
        let returned = queue
            .queue_handle()
            .push_with_lane(rejected.clone(), Lane::High)
            .unwrap_err();
        assert!(Arc::ptr_eq(&rejected, &returned));
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.try_pop().unwrap().path().path, "occupied");
        queue.push(returned).unwrap();
        assert_eq!(queue.try_pop().unwrap().path().path, "rejected");
    }

    #[test]
    fn unregister_removes_only_that_generation_and_promotes_waiting_work() {
        let queue = SchedulingQueue::new(1);
        let old = make_mailbox("same-path");
        let next = make_mailbox("same-path");
        let other = make_mailbox("other");
        for mailbox in [&old, &next, &other] {
            assert!(queue.register(mailbox));
            assert!(queue.enqueue_registered(mailbox.clone(), Lane::Normal));
        }
        queue.unregister(&old);
        assert!(!queue.enqueue_registered(old, Lane::High));
        assert!(Arc::ptr_eq(&queue.try_pop().unwrap(), &next));
        assert!(Arc::ptr_eq(&queue.try_pop().unwrap(), &other));
        assert!(queue.is_empty());
        assert_eq!(queue.deferred_len(), 0);
        queue.close();
        assert!(!queue.register(&next));
        assert!(queue.push(other).is_err());
    }

    #[test]
    fn a_stale_weak_registration_does_not_block_live_work() {
        let queue = SchedulingQueue::new(1);
        let first = make_mailbox("first");
        let stale = make_mailbox("stale");
        let last = make_mailbox("last");
        for mailbox in [&first, &stale, &last] {
            assert!(queue.register(mailbox));
            assert!(queue.enqueue_registered(mailbox.clone(), Lane::Normal));
        }
        drop(stale);
        assert_eq!(queue.try_pop().unwrap().path().path, "first");
        assert_eq!(queue.try_pop().unwrap().path().path, "last");
        assert_eq!(queue.deferred_len(), 0);
    }

    #[test]
    fn closing_releases_ready_ownership_but_not_a_running_worker() {
        let queue = SchedulingQueue::new(1);
        let running = make_mailbox("running");
        let resident = make_mailbox("resident");
        let deferred = make_mailbox("deferred");
        assert!(queue.register(&running));
        assert!(running.schedule_state().try_enqueue());
        assert!(queue.enqueue_registered(running.clone(), Lane::Normal));
        let _processing = queue.try_pop().unwrap();
        for mailbox in [&resident, &deferred] {
            assert!(queue.register(mailbox));
            assert!(mailbox.schedule_state().try_enqueue());
            assert!(queue.enqueue_registered(mailbox.clone(), Lane::Normal));
        }
        queue.close();
        assert!(resident.schedule_state().try_enqueue());
        assert!(deferred.schedule_state().try_enqueue());
        assert!(!running.schedule_state().try_enqueue());
        assert!(queue.is_empty());
        assert_eq!(queue.deferred_len(), 0);
    }

    #[test]
    fn concurrent_saturation_never_exceeds_capacity_or_loses_admitted_entries() {
        let queue = Arc::new(SchedulingQueue::new(3));
        let consumer_queue = queue.clone();
        let consumer = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut seen = std::collections::HashSet::new();
            while seen.len() < 400 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "lost an admitted entry"
                );
                if let Some(mailbox) = consumer_queue.try_pop() {
                    assert!(seen.insert(mailbox.path().path.clone()), "duplicate entry");
                } else {
                    std::thread::yield_now();
                }
                assert!(consumer_queue.len() <= 3);
            }
        });
        let producers: Vec<_> = (0..4)
            .map(|producer| {
                let queue = queue.clone();
                std::thread::spawn(move || {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    for n in 0..100 {
                        let mut mailbox = make_mailbox(&format!("{producer}/{n}"));
                        loop {
                            assert!(
                                std::time::Instant::now() < deadline,
                                "queue failed to release admission capacity"
                            );
                            match queue.push_with_lane(
                                mailbox,
                                if n % 2 == 0 { Lane::High } else { Lane::Normal },
                            ) {
                                Ok(()) => break,
                                Err(returned) => {
                                    mailbox = returned;
                                    std::thread::yield_now();
                                }
                            }
                        }
                        assert!(queue.len() <= 3);
                    }
                })
            })
            .collect();
        for producer in producers {
            producer.join().unwrap();
        }
        consumer.join().unwrap();
        assert!(queue.is_empty());
    }
}
