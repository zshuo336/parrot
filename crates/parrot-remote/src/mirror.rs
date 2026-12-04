//! Bounded local or negotiated direct remote shadow mailbox admission.
//!
//! Policies see the original application path, before forwarding aliases. A
//! shadow is an independent ordinary TELL, never a second reply, durable write
//! or completion receipt. The host's LocalLookup must return raw local refs.
use crate::{
    codec_registry::CodecRegistry,
    ingress::{
        unwind::{self, Cleanup},
        LocalLookup,
    },
};
use parrot_api::trace::TraceContext;
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, Weak,
    },
    time::Duration,
};
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

#[cfg(test)]
pub(crate) mod notification_contracts;
mod path_mailboxes;
mod playback;
pub use playback::{MirrorPlaybackCommand, MirrorPlaybackSnapshot};

/// Local source prefix matching; the longest policy wins. A shadow may be a
/// canonical local path or a negotiated direct parrot://node/path destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireMirrorPolicy {
    pub source_prefix: String,
    pub shadow_path: String,
}
#[derive(Clone, Copy, Debug)]
pub struct WireMirrorOptions {
    /// Includes the active attempt as well as queued messages.
    pub capacity: usize,
    /// Encoded payload plus source path and type key; decoded memory is not bounded.
    pub max_message_bytes: usize,
    pub max_pending_bytes: usize,
    /// Starts at admission, including queue wait; cooperative cancellation only.
    pub delivery_timeout: Duration,
}
impl Default for WireMirrorOptions {
    fn default() -> Self {
        Self {
            capacity: 256,
            max_message_bytes: 1024 * 1024,
            max_pending_bytes: 8 * 1024 * 1024,
            delivery_timeout: Duration::from_millis(100),
        }
    }
}
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WireMirrorError {
    #[error("mirror requires a canonical source and distinct local or qualified shadow path of at most 4096 bytes")]
    InvalidPolicy,
    #[error("remote shadow requires a bound remote system and another node identity")]
    RemoteUnavailable,
    #[error("invalid mirror capacity, byte budget or timeout")]
    InvalidOptions,
    #[error("mirror registration requires a Tokio runtime")]
    NoRuntime,
    #[error("mirror registry is closed")]
    Closed,
    #[error("at most 64 registered policies and 64 unfinished workers, including retiring policies, are allowed")]
    RegistryFull,
    #[error("mirror group contains a duplicate or already registered source prefix")]
    Conflict,
}
use crate::component_instance::ComponentAddress;
pub(crate) use parrot_config::actor_acl::canonical_actor_path as canonical;

/// A management-only selector. The actual frame retains its normal qualified
/// actor path for ACL checks. Legacy policy registries reject this scheme.
pub fn instance_shadow(address: &ComponentAddress) -> Result<String, WireMirrorError> {
    let selector = format!(
        "parrot-instance://{}/{}/{}{}",
        address.node,
        uuid::Uuid::from_bytes(address.generation).simple(),
        address.component,
        address.path
    );
    if parse_instance_shadow(&selector).as_ref() != Some(address) {
        return Err(WireMirrorError::InvalidPolicy);
    }
    Ok(selector)
}

pub fn parse_instance_shadow(selector: &str) -> Option<ComponentAddress> {
    let rest = selector.strip_prefix("parrot-instance://")?;
    if selector.len() > 4096 {
        return None;
    }
    let (node, rest) = rest.split_once('/')?;
    parrot_config::endpoint::validate_node_id(node).ok()?;
    let (generation, rest) = rest.split_once('/')?;
    if generation.len() != 32
        || !generation
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let (component, _) = rest.split_once('/')?;
    let path = &rest[component.len()..];
    if component.is_empty()
        || component.len() > 1024
        || !canonical(&format!("/{component}"))
        || !path.starts_with("/user/")
        || !canonical(path)
    {
        return None;
    }
    Some(ComponentAddress {
        node: node.into(),
        generation: *uuid::Uuid::parse_str(generation).ok()?.as_bytes(),
        component: component.into(),
        path: path.into(),
    })
}

pub fn session_shadow(
    instance: &str,
    slot: crate::mirror_control::MirrorSessionId,
) -> Result<String, WireMirrorError> {
    if slot.sequence == 0 || parse_instance_shadow(instance).is_none() {
        return Err(WireMirrorError::InvalidPolicy);
    }
    Ok(format!(
        "parrot-session://{}/{}/{}",
        uuid::Uuid::from_bytes(slot.incarnation).simple(),
        slot.sequence,
        instance
    ))
}

fn split_session(selector: &str) -> Option<(crate::mirror_control::MirrorSessionId, &str)> {
    let rest = selector.strip_prefix("parrot-session://")?;
    let (inc, rest) = rest.split_once('/')?;
    let (seq, instance) = rest.split_once('/')?;
    let sequence = seq.parse::<u64>().ok()?;
    if inc.len() != 32
        || seq.len() > 20
        || sequence == 0
        || !instance.starts_with("parrot-instance://")
    {
        return None;
    }
    Some((
        crate::mirror_control::MirrorSessionId {
            incarnation: *uuid::Uuid::parse_str(inc).ok()?.as_bytes(),
            sequence,
        },
        instance,
    ))
}
fn bound_instance(path: &str) -> Option<ComponentAddress> {
    parse_instance_shadow(split_session(path).map_or(path, |(_, instance)| instance))
}
pub(crate) fn is_remote_shadow(path: &str) -> bool {
    remote_shadow(path).is_some() || bound_instance(path).is_some()
}
/// Canonical qualified shadow destination. Never accepts network endpoints,
/// aliases or arbitrary URL schemes; the authenticated node table owns routing.
pub(crate) fn remote_shadow(path: &str) -> Option<(&str, &str)> {
    let qualified = path.strip_prefix("parrot://")?;
    let (node, tail) = qualified.split_once('/')?;
    let local = &path[path.len() - tail.len() - 1..];
    if path.len() > 4096
        || parrot_config::endpoint::validate_node_id(node).is_err()
        || !canonical(local)
        || local == "/"
    {
        return None;
    }
    Some((node, local))
}
fn matches(prefix: &str, path: &str) -> bool {
    prefix == "/"
        || path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|s| s.starts_with('/'))
}
impl WireMirrorPolicy {
    pub fn new(source_prefix: impl Into<String>, shadow_path: impl Into<String>) -> Self {
        Self {
            source_prefix: source_prefix.into(),
            shadow_path: shadow_path.into(),
        }
    }
    pub fn validate(&self) -> Result<(), WireMirrorError> {
        if !canonical(&self.source_prefix)
            || (!canonical(&self.shadow_path) && !is_remote_shadow(&self.shadow_path))
            || self.shadow_path == "/"
            || self.source_prefix == self.shadow_path
        {
            return Err(WireMirrorError::InvalidPolicy);
        }
        Ok(())
    }
}
impl WireMirrorOptions {
    pub fn validate(self) -> Result<(), WireMirrorError> {
        if self.capacity == 0
            || self.capacity > 65_536
            || self.max_message_bytes == 0
            || self.max_message_bytes > self.max_pending_bytes
            || self.max_pending_bytes > 64 * 1024 * 1024
            || self.delivery_timeout.is_zero()
            || self.delivery_timeout > Duration::from_secs(60)
        {
            return Err(WireMirrorError::InvalidOptions);
        }
        Ok(())
    }
}
/// Concurrent snapshots are approximate. After wait_closed, enqueued equals
/// delivered + failed + timed_out + cancelled. Delivered means mailbox admission.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WireMirrorStats {
    pub enqueued: u64,
    pub full: u64,
    /// Local copies rejected by a missing, failing or panicking encoder.
    pub copy_failed: u64,
    pub oversized: u64,
    pub delivered: u64,
    pub failed: u64,
    pub timed_out: u64,
    pub cancelled: u64,
    /// Attempts with at least one isolated callback/future/destructor panic.
    pub panicked_attempts: u64,
}
#[derive(Default)]
struct Counters {
    enqueued: AtomicU64,
    full: AtomicU64,
    copy_failed: AtomicU64,
    oversized: AtomicU64,
    delivered: AtomicU64,
    failed: AtomicU64,
    timed_out: AtomicU64,
    cancelled: AtomicU64,
    panicked_attempts: AtomicU64,
}
impl Counters {
    fn snapshot(&self) -> WireMirrorStats {
        let get = |v: &AtomicU64| v.load(Ordering::Relaxed);
        WireMirrorStats {
            enqueued: get(&self.enqueued),
            full: get(&self.full),
            copy_failed: get(&self.copy_failed),
            oversized: get(&self.oversized),
            delivered: get(&self.delivered),
            failed: get(&self.failed),
            timed_out: get(&self.timed_out),
            cancelled: get(&self.cancelled),
            panicked_attempts: get(&self.panicked_attempts),
        }
    }
}
struct Job {
    type_key: String,
    payload: Vec<u8>,
    context: Option<TraceContext>,
    deadline: tokio::time::Instant,
    held_at_offer: Duration,
    _slot: OwnedSemaphorePermit,
    _bytes: OwnedSemaphorePermit,
}
struct Entry {
    policy: WireMirrorPolicy,
    owners: LocalOwners,
    source_session: Option<crate::mirror_control::MirrorSessionId>,
    instance: Option<ComponentAddress>,
    admission: Mutex<Admission>,
    path_mailboxes: path_mailboxes::PathMailboxes,
    path_stream: Option<crate::mirror_control::path_journal::PathStream>,
    track_remote_mailbox: bool,
    options: WireMirrorOptions,
    sender: mpsc::Sender<Job>,
    slots: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    cancel: CancellationToken,
    closed: watch::Receiver<bool>,
    done: watch::Sender<bool>,
    counters: Arc<Counters>,
    playback: std::sync::OnceLock<playback::Gate>,
}

type LocalActor = Arc<dyn parrot_api::address::ActorRef>;
#[derive(Default)]
struct LocalOwners {
    source: Option<LocalActor>,
    target: Option<LocalActor>,
}
pub(crate) struct AssemblyOwners<'a> {
    pub actors: &'a BTreeMap<String, LocalActor>,
    pub bind_sources: bool,
}
// A worker may be destroyed while a synchronous encoder runs on another thread.
// The shared receipt and worker slot retire only after both owners have finished.
#[derive(Default)]
struct Admission {
    closed: bool,
    sealed: bool,
    published: bool,
    unconfirmed_remote_path: bool,
    encoders: usize,
    worker_done: bool,
    permit: Option<OwnedSemaphorePermit>,
}
impl Entry {
    fn held_time(&self) -> Duration {
        self.playback
            .get()
            .map_or(Duration::ZERO, playback::Gate::held_time)
    }
    fn interruption(&self, deadline: tokio::time::Instant) -> Option<Outcome> {
        if self.admission.lock().unwrap().closed {
            Some(Outcome::Cancelled)
        } else if tokio::time::Instant::now() >= deadline {
            Some(Outcome::TimedOut)
        } else {
            None
        }
    }
    fn finish(&self) {
        let permit = {
            let mut admission = self.admission.lock().unwrap();
            if admission.worker_done && admission.encoders == 0 {
                admission.permit.take()
            } else {
                None
            }
        };
        if let Some(permit) = permit {
            // A waiter owns its waker, which may synchronously reenter close.
            // Notify with no admission lock; retain the worker slot through wake.
            let cleanup = Cleanup::default();
            let _ = cleanup.call(|| self.done.send_replace(true));
            cleanup.dispose(permit);
        }
    }
}
struct Encoding<'a>(&'a Entry);
impl Drop for Encoding<'_> {
    fn drop(&mut self) {
        let mut gate = self.0.admission.lock().unwrap();
        gate.encoders -= 1;
        drop(gate);
        self.0.finish();
    }
}
/// Dropping a handle does not remove its policy. Call close to stop this exact
/// generation; a replaced handle cannot cancel its successor.
#[derive(Clone)]
pub struct WireMirrorHandle(Arc<Entry>);
impl WireMirrorHandle {
    /// Read capability supplied by this assembly's exact local shadow reference.
    pub fn shadow_state_view(&self) -> Option<parrot_api::published_state::StateView> {
        self.0.owners.target.as_ref()?.published_state()
    }

    /// Enable operator-paced dispatch for this exact shadow generation. Its bounded
    /// queue retains copies at a breakpoint. Only intentional worker holds are
    /// excluded from the deadline of each pending copy.
    pub fn enable_playback(&self) {
        self.0.playback.get_or_init(Default::default);
    }

    pub fn playback(
        &self,
        command: MirrorPlaybackCommand,
    ) -> Result<MirrorPlaybackSnapshot, &'static str> {
        if self.0.cancel.is_cancelled() {
            return Err("mirror generation is retiring");
        }
        let gate = self.0.playback.get().ok_or("mirror playback is disabled")?;
        gate.control(command, None)
    }

    pub fn close(&self) {
        let mut retiring = RetireMirrors::default();
        retiring.fence(self);
    }
    /// Offer a local message through its registered codec without transferring
    /// primary ownership. Reserve a worst-case message budget before invoking
    /// user code; encoder allocations and execution time cannot be sandboxed.
    /// Unknown or failing codecs affect only the shadow. Reentrant callbacks are
    /// allowed; no registry or admission lock is held while encoding.
    pub fn offer_local(&self, source: &str, message: &parrot_api::types::BoxedMessage) {
        let entry = &self.0;
        if !canonical(source)
            || !matches(&entry.policy.source_prefix, source)
            || source == entry.policy.shadow_path
        {
            return;
        }
        let (_encoding, slot, mut bytes) = {
            let mut gate = entry.admission.lock().unwrap();
            if gate.closed || gate.sealed {
                return;
            }
            let permits = entry
                .slots
                .clone()
                .try_acquire_owned()
                .ok()
                .and_then(|slot| {
                    entry
                        .bytes
                        .clone()
                        .try_acquire_many_owned(entry.options.max_message_bytes as u32)
                        .ok()
                        .map(|bytes| (slot, bytes))
                });
            let Some((slot, bytes)) = permits else {
                entry.counters.full.fetch_add(1, Ordering::Relaxed);
                return;
            };
            gate.encoders += 1;
            (Encoding(entry), slot, bytes)
        };
        let deadline = tokio::time::Instant::now() + entry.options.delivery_timeout;
        let held_at_offer = entry.held_time();
        let cleanup = Cleanup::default();
        let _panic_receipt = PanicReceipt {
            cleanup: &cleanup,
            counters: &entry.counters,
        };
        let encoded = cleanup.call(|| CodecRegistry::global().encode_outgoing(message));
        let (type_key, payload) = match encoded {
            Ok(Ok(encoded)) => encoded,
            _ => {
                entry.counters.copy_failed.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        let size = source
            .len()
            .checked_add(type_key.len())
            .and_then(|n| n.checked_add(payload.len()));
        let Some(size) = size.filter(|n| *n <= entry.options.max_message_bytes) else {
            entry.counters.oversized.fetch_add(1, Ordering::Relaxed);
            return;
        };
        drop(bytes.split(entry.options.max_message_bytes - size));
        let mut gate = entry.admission.lock().unwrap();
        if gate.closed || gate.sealed {
            return;
        }
        let job = Job {
            type_key,
            payload,
            context: TraceContext::current(),
            deadline,
            held_at_offer,
            _slot: slot,
            _bytes: bytes,
        };
        let (result, wakes) = entry.sender.try_send_deferred(job);
        if result.is_ok() {
            gate.published = true;
            entry.counters.enqueued.fetch_add(1, Ordering::Relaxed);
        } else {
            entry.counters.full.fetch_add(1, Ordering::Relaxed);
        }
        drop(gate);
        cleanup.dispose(wakes);
        cleanup.dispose(result);
    }
    pub fn stats(&self) -> WireMirrorStats {
        self.0.counters.snapshot()
    }
    pub fn is_closed(&self) -> bool {
        *self.0.closed.borrow()
    }
    /// Waits for all accepted jobs and user futures to retire, not just cancellation.
    pub async fn wait_closed(&self) {
        crate::transport::notify_safely(async {
            let mut rx = self.0.closed.clone();
            while !*rx.borrow_and_update() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
    }
}
// Commit every fence before notifying. Callers with an outer ownership lock
// keep this owner outside that guard so early returns also unlock first.
#[derive(Default)]
pub(crate) struct RetireMirrors(Vec<WireMirrorHandle>);
impl RetireMirrors {
    fn fence(&mut self, handle: &WireMirrorHandle) {
        handle.0.admission.lock().unwrap().closed = true;
        self.0.push(handle.clone());
    }
    pub(crate) fn notify(&mut self) {
        let cleanup = Cleanup::default();
        for handle in self.0.drain(..) {
            let _ = cleanup.call(|| handle.0.cancel.cancel());
            cleanup.dispose(handle);
        }
    }
}
impl Drop for RetireMirrors {
    fn drop(&mut self) {
        self.notify();
    }
}
/// Owns an atomically installed set of policies. Drop removes only these exact
/// generations and fences new copies. Await close for actual worker/encoder cleanup.
pub struct WireMirrorGroup {
    state: Weak<Mutex<RegistryState>>,
    enabled: Weak<AtomicBool>,
    handles: Vec<WireMirrorHandle>,
}
impl WireMirrorGroup {
    pub(crate) fn seal(&self) {
        for handle in &self.handles {
            handle.0.admission.lock().unwrap().sealed = true;
            // Legacy retirement must drain admitted copies even at a breakpoint.
            if let Some(gate) = handle.0.playback.get() {
                let _ = gate.control(MirrorPlaybackCommand::Resume, None);
            }
        }
    }

    pub(crate) fn control_source(
        &self,
        prefix: &str,
        command: MirrorPlaybackCommand,
        expected: Option<u64>,
    ) -> Result<MirrorPlaybackSnapshot, &'static str> {
        let handle = self
            .handles
            .iter()
            .find(|handle| handle.0.policy.source_prefix == prefix)
            .ok_or("no mirror policy with this exact source prefix")?;
        if !self.is_current() {
            return Err("mirror policy has been superseded");
        }
        handle
            .0
            .playback
            .get_or_init(Default::default)
            .control(command, expected)
    }
    // Read after sealing or closing when using this as a retirement proof.
    pub(crate) fn published(&self) -> bool {
        self.handles
            .iter()
            .any(|h| h.0.admission.lock().unwrap().published)
    }
    pub(crate) async fn confirm_legacy_admissions(&self) -> Result<(), String> {
        self.seal();
        for handle in &self.handles {
            let entry = &handle.0;
            // Once sealed, a never-published path has no mailbox to retire.
            if entry.instance.is_none() && !entry.admission.lock().unwrap().published {
                continue;
            }
            // Each encoder, queued copy and active delivery owns a slot until
            // its outcome is recorded. Let pending receipts arrive before close.
            let _idle = entry
                .slots
                .clone()
                .acquire_many_owned(entry.options.capacity as u32)
                .await
                .map_err(|_| "mirror admissions abandoned")?;
            let stats = handle.stats();
            if stats.enqueued != stats.delivered {
                return Err("legacy mirror delivery lacks a target admission receipt".into());
            }
            if entry.instance.is_none() {
                if remote_shadow(&entry.policy.shadow_path).is_none() {
                    entry.path_mailboxes.wait().await?;
                } else if !entry.track_remote_mailbox
                    || entry.admission.lock().unwrap().unconfirmed_remote_path
                {
                    return Err("legacy mirror lacks an exact remote path mailbox receipt".into());
                }
                if let Some(stream) = &entry.path_stream {
                    stream.drained().await?;
                }
            }
        }
        Ok(())
    }
    pub(crate) fn is_finished(&self) -> bool {
        self.handles.iter().all(|handle| *handle.0.closed.borrow())
    }
    pub(crate) fn is_current(&self) -> bool {
        self.state.upgrade().is_some_and(|state| {
            let state = state.lock().unwrap();
            state.open
                && self.handles.iter().all(|handle| {
                    !handle.0.admission.lock().unwrap().closed
                        && state
                            .entries
                            .get(&handle.0.policy.source_prefix)
                            .is_some_and(|entry| Arc::ptr_eq(entry, &handle.0))
                })
        })
    }
    pub fn handle_for(&self, source: &str) -> Option<WireMirrorHandle> {
        self.handles
            .iter()
            .filter(|h| matches(&h.0.policy.source_prefix, source))
            .max_by_key(|h| h.0.policy.source_prefix.len())
            .cloned()
    }
    pub fn cancel(&self) {
        let mut retiring = RetireMirrors::default();
        self.retire_into(&mut retiring);
    }
    pub(crate) fn retire_into(&self, retiring: &mut RetireMirrors) {
        if let Some(state) = self.state.upgrade() {
            let mut state = state.lock().unwrap();
            for handle in &self.handles {
                let key = &handle.0.policy.source_prefix;
                if state
                    .entries
                    .get(key)
                    .is_some_and(|entry| Arc::ptr_eq(entry, &handle.0))
                {
                    state.entries.remove(key);
                }
                retiring.fence(handle);
            }
            if let Some(enabled) = self.enabled.upgrade() {
                enabled.store(!state.entries.is_empty(), Ordering::Release);
            }
        } else {
            for handle in &self.handles {
                retiring.fence(handle);
            }
        }
    }
    pub async fn close(&self) {
        self.cancel();
        for handle in &self.handles {
            handle.wait_closed().await;
        }
    }
}
impl Drop for WireMirrorGroup {
    fn drop(&mut self) {
        self.cancel();
    }
}
struct RegistryState {
    open: bool,
    entries: BTreeMap<String, Arc<Entry>>,
}
pub(crate) struct WireMirrorRegistry {
    pub(crate) path_journal: Option<Arc<crate::mirror_control::path_journal::PathJournal>>,
    state: Arc<Mutex<RegistryState>>,
    enabled: Arc<AtomicBool>,
    workers: Arc<Semaphore>,
    tasks: TaskTracker,
    local: Weak<dyn LocalLookup>,
    remote: Mutex<Weak<crate::RemoteActorSystem>>,
}
impl WireMirrorRegistry {
    pub(crate) fn new(local: &Arc<dyn LocalLookup>) -> Self {
        Self {
            state: Arc::new(Mutex::new(RegistryState {
                open: true,
                entries: BTreeMap::new(),
            })),
            enabled: Arc::new(AtomicBool::new(false)),
            workers: Arc::new(Semaphore::new(64)),
            tasks: TaskTracker::new(),
            local: Arc::downgrade(local),
            remote: Mutex::new(Weak::new()),
            path_journal: None,
        }
    }
    pub(crate) fn attach_remote(&self, system: Weak<crate::RemoteActorSystem>) {
        *self.remote.lock().unwrap() = system;
    }
    fn check_target(
        &self,
        policy: &WireMirrorPolicy,
        source_session: Option<crate::mirror_control::MirrorSessionId>,
    ) -> Result<(), WireMirrorError> {
        let instance = bound_instance(&policy.shadow_path);
        if let Some(node) = instance
            .as_ref()
            .map(|a| a.node.as_str())
            .or_else(|| remote_shadow(&policy.shadow_path).map(|(node, _)| node))
        {
            let system = self
                .remote
                .lock()
                .unwrap()
                .upgrade()
                .ok_or(WireMirrorError::RemoteUnavailable)?;
            if node == system.config.node_id {
                let address = instance
                    .as_ref()
                    .ok_or(WireMirrorError::RemoteUnavailable)?;
                if matches(&policy.source_prefix, &address.path) {
                    return Err(WireMirrorError::InvalidPolicy);
                }
                let (slot, _) =
                    split_session(&policy.shadow_path).ok_or(WireMirrorError::InvalidPolicy)?;
                return system
                    .ingress
                    .mirror_targets
                    .has_local_binding(slot, address, source_session)
                    .then_some(())
                    .ok_or(WireMirrorError::RemoteUnavailable);
            }
            if let Some(address) = &instance {
                system
                    .component_peer(node)
                    .and_then(|peer| peer.connect_shadow(address))
                    .map_err(|_| WireMirrorError::RemoteUnavailable)?;
            }
        }
        Ok(())
    }
    pub(crate) fn register(
        &self,
        policy: WireMirrorPolicy,
        options: WireMirrorOptions,
    ) -> Result<WireMirrorHandle, WireMirrorError> {
        policy.validate()?;
        self.check_target(&policy, None)?;
        options.validate()?;
        let runtime =
            tokio::runtime::Handle::try_current().map_err(|_| WireMirrorError::NoRuntime)?;
        let mut retiring = RetireMirrors::default();
        let mut state = self.state.lock().unwrap();
        if !state.open {
            return Err(WireMirrorError::Closed);
        }
        // Closed handles do not remove their policies. Bound retained registry
        // metadata as well as live/retiring workers.
        if state.entries.len() >= 64 && !state.entries.contains_key(&policy.source_prefix) {
            return Err(WireMirrorError::RegistryFull);
        }
        let permit = self
            .workers
            .clone()
            .try_acquire_owned()
            .map_err(|_| WireMirrorError::RegistryFull)?;
        let entry = self.spawn(
            policy,
            options,
            permit,
            &runtime,
            None,
            LocalOwners::default(),
        );
        if let Some(old) = state
            .entries
            .insert(entry.policy.source_prefix.clone(), entry.clone())
        {
            retiring.fence(&WireMirrorHandle(old));
        }
        self.enabled.store(true, Ordering::Release);
        Ok(WireMirrorHandle(entry))
    }
    fn spawn(
        &self,
        policy: WireMirrorPolicy,
        options: WireMirrorOptions,
        permit: OwnedSemaphorePermit,
        runtime: &tokio::runtime::Handle,
        source_session: Option<crate::mirror_control::MirrorSessionId>,
        owners: LocalOwners,
    ) -> Arc<Entry> {
        let (sender, receiver) = mpsc::channel(options.capacity);
        let (done, closed) = watch::channel(false);
        let instance = bound_instance(&policy.shadow_path);
        let track_remote_mailbox = source_session.is_some()
            && instance.is_none()
            && remote_shadow(&policy.shadow_path).is_some();
        let entry = Arc::new(Entry {
            path_stream: source_session
                .filter(|_| instance.is_none())
                .zip(self.path_journal.as_ref())
                .map(|(session, journal)| {
                    crate::mirror_control::path_journal::PathStream::new(
                        journal.clone(),
                        session,
                        &policy.source_prefix,
                        &policy.shadow_path,
                    )
                }),
            instance,
            owners,
            source_session,
            track_remote_mailbox,
            path_mailboxes: Default::default(),
            policy,
            admission: Mutex::new(Admission {
                permit: Some(permit),
                ..Admission::default()
            }),
            options,
            sender,
            slots: Arc::new(Semaphore::new(options.capacity)),
            bytes: Arc::new(Semaphore::new(options.max_pending_bytes)),
            cancel: CancellationToken::new(),
            closed,
            done,
            counters: Arc::new(Counters::default()),
            playback: Default::default(),
        });
        // Construct the owner outside the async body: an unpolled task still
        // drains its receiver and publishes its retirement receipt on drop.
        let worker = Worker {
            entry: entry.clone(),
            local: self.local.clone(),
            remote: self.remote.lock().unwrap().clone(),
            receiver,
            active: None,
        };
        self.tasks
            .spawn_on(crate::transport::notify_safely(worker.run()), runtime);
        entry
    }
    /// All-or-nothing ownership, without replacing an existing source policy.
    pub(crate) fn register_group(
        &self,
        policies: Vec<(WireMirrorPolicy, WireMirrorOptions)>,
    ) -> Result<WireMirrorGroup, WireMirrorError> {
        self.replace_group(None, policies)
    }
    /// Replace only a still-current owned group. Validation and reservation
    /// precede commit; a conflict or exhausted budget preserves the old group.
    pub(crate) fn replace_group(
        &self,
        previous: Option<&WireMirrorGroup>,
        policies: Vec<(WireMirrorPolicy, WireMirrorOptions)>,
    ) -> Result<WireMirrorGroup, WireMirrorError> {
        let mut retiring = RetireMirrors::default();
        self.replace_group_deferred(previous, policies, &mut retiring, None, None)
    }
    pub(crate) fn replace_group_deferred(
        &self,
        previous: Option<&WireMirrorGroup>,
        policies: Vec<(WireMirrorPolicy, WireMirrorOptions)>,
        retiring: &mut RetireMirrors,
        source_session: Option<crate::mirror_control::MirrorSessionId>,
        local_owners: Option<AssemblyOwners<'_>>,
    ) -> Result<WireMirrorGroup, WireMirrorError> {
        if policies.len() > 64 {
            return Err(WireMirrorError::RegistryFull);
        }
        let runtime =
            tokio::runtime::Handle::try_current().map_err(|_| WireMirrorError::NoRuntime)?;
        let mut sources = std::collections::BTreeSet::new();
        for (policy, options) in &policies {
            policy.validate()?;
            if local_owners.as_ref().is_some_and(|owners| {
                !canonical(&policy.shadow_path)
                    || !owners.actors.contains_key(&policy.shadow_path)
                    || (owners.bind_sources && !owners.actors.contains_key(&policy.source_prefix))
            }) {
                return Err(WireMirrorError::InvalidPolicy);
            }
            self.check_target(policy, source_session)?;
            options.validate()?;
            if !sources.insert(policy.source_prefix.as_str()) {
                return Err(WireMirrorError::Conflict);
            }
        }
        let mut state = self.state.lock().unwrap();
        if !state.open {
            return Err(WireMirrorError::Closed);
        }
        if let Some(previous) = previous {
            if !Weak::ptr_eq(&previous.state, &Arc::downgrade(&self.state))
                || previous.handles.iter().any(|handle| {
                    handle.0.admission.lock().unwrap().closed
                        || !state
                            .entries
                            .get(&handle.0.policy.source_prefix)
                            .is_some_and(|entry| Arc::ptr_eq(entry, &handle.0))
                })
            {
                return Err(WireMirrorError::Conflict);
            }
        }
        let owned = |source: &str| {
            previous.is_some_and(|group| {
                group
                    .handles
                    .iter()
                    .any(|handle| handle.0.policy.source_prefix == source)
            })
        };
        if state.entries.len() - previous.map_or(0, |group| group.handles.len()) + policies.len()
            > 64
        {
            return Err(WireMirrorError::RegistryFull);
        }
        if sources
            .iter()
            .any(|source| state.entries.contains_key(*source) && !owned(source))
        {
            return Err(WireMirrorError::Conflict);
        }
        let mut permits = self
            .workers
            .clone()
            .try_acquire_many_owned(policies.len() as u32)
            .map_err(|_| WireMirrorError::RegistryFull)?;
        let mut handles = Vec::with_capacity(policies.len());
        if let Some(previous) = previous {
            for handle in &previous.handles {
                state.entries.remove(&handle.0.policy.source_prefix);
                retiring.fence(handle);
            }
        }
        for (policy, options) in policies {
            let owners = local_owners
                .as_ref()
                .map_or_else(LocalOwners::default, |owners| LocalOwners {
                    source: owners
                        .bind_sources
                        .then(|| owners.actors[&policy.source_prefix].clone()),
                    target: Some(owners.actors[&policy.shadow_path].clone()),
                });
            let entry = self.spawn(
                policy,
                options,
                permits.split(1).expect("reserved worker"),
                &runtime,
                source_session,
                owners,
            );
            state
                .entries
                .insert(entry.policy.source_prefix.clone(), entry.clone());
            handles.push(WireMirrorHandle(entry));
        }
        self.enabled
            .store(!state.entries.is_empty(), Ordering::Release);
        Ok(WireMirrorGroup {
            state: Arc::downgrade(&self.state),
            enabled: Arc::downgrade(&self.enabled),
            handles,
        })
    }
    pub(crate) fn remove(&self, prefix: &str) -> Option<WireMirrorHandle> {
        let mut retiring = RetireMirrors::default();
        let mut state = self.state.lock().unwrap();
        let entry = state.entries.remove(prefix)?;
        let handle = WireMirrorHandle(entry);
        retiring.fence(&handle);
        self.enabled
            .store(!state.entries.is_empty(), Ordering::Release);
        Some(handle)
    }
    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }
    pub(crate) fn select(&self, source: &str) -> Option<WireMirrorHandle> {
        if !self.enabled.load(Ordering::Acquire) || !canonical(source) {
            return None;
        }
        let state = self.state.lock().unwrap();
        if !state.open {
            return None;
        }
        state
            .entries
            .values()
            .filter(|e| matches(&e.policy.source_prefix, source))
            .max_by_key(|e| e.policy.source_prefix.len())
            .cloned()
            .map(WireMirrorHandle)
    }
    #[cfg(test)]
    pub(crate) fn offer(&self, source: &str, type_key: &str, payload: &[u8]) {
        if let Some(handle) = self.select(source) {
            handle.offer_bytes(source, type_key, payload);
        }
    }
}
impl WireMirrorHandle {
    pub(crate) fn source_owner(&self) -> Option<(&str, &dyn parrot_api::address::ActorRef)> {
        self.0
            .owners
            .source
            .as_deref()
            .map(|owner| (self.0.policy.source_prefix.as_str(), owner))
    }
    pub(crate) fn offer_bytes(&self, source: &str, type_key: &str, payload: &[u8]) {
        let entry = &self.0;
        // Replacement fences this exact entry before releasing the registry lock.
        let mut gate = entry.admission.lock().unwrap();
        if source == entry.policy.shadow_path || gate.closed || gate.sealed {
            return;
        }
        let size = payload
            .len()
            .checked_add(source.len())
            .and_then(|n| n.checked_add(type_key.len()));
        let Some(size) = size.filter(|n| *n <= entry.options.max_message_bytes) else {
            entry.counters.oversized.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let permits = entry
            .slots
            .clone()
            .try_acquire_owned()
            .ok()
            .and_then(|slot| {
                entry
                    .bytes
                    .clone()
                    .try_acquire_many_owned(size as u32)
                    .ok()
                    .map(|bytes| (slot, bytes))
            });
        let Some((slot, bytes)) = permits else {
            entry.counters.full.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let deadline = tokio::time::Instant::now() + entry.options.delivery_timeout;
        let held_at_offer = entry.held_time();
        // Own only the bounded slice, not a clone retaining a whole batch or
        // a user-defined Bytes owner with a destructor on the primary path.
        let job = Job {
            type_key: type_key.to_owned(),
            payload: payload.to_vec(),
            context: TraceContext::current(),
            deadline,
            held_at_offer,
            _slot: slot,
            _bytes: bytes,
        };
        let (result, wakes) = entry.sender.try_send_deferred(job);
        if result.is_ok() {
            gate.published = true;
            entry.counters.enqueued.fetch_add(1, Ordering::Relaxed);
        } else {
            entry.counters.full.fetch_add(1, Ordering::Relaxed);
        }
        drop(gate);
        let cleanup = Cleanup::default();
        cleanup.dispose(wakes);
        cleanup.dispose(result);
    }
}
impl WireMirrorRegistry {
    pub(crate) fn close_admission(&self) {
        let mut state = self.state.lock().unwrap();
        state.open = false;
        self.enabled.store(false, Ordering::Release);
        for entry in state.entries.values() {
            entry.admission.lock().unwrap().closed = true;
        }
    }
    pub(crate) fn close(&self) {
        let mut retiring = RetireMirrors::default();
        let mut state = self.state.lock().unwrap();
        state.open = false;
        self.enabled.store(false, Ordering::Release);
        for entry in std::mem::take(&mut state.entries).into_values() {
            retiring.fence(&WireMirrorHandle(entry));
        }
        drop(state);
        let _ = Cleanup::default().call(|| self.tasks.close());
    }
    pub(crate) async fn wait_closed(&self) {
        crate::transport::notify_safely(async {
            self.tasks.wait().await;
            // Includes local encoders outliving their worker/runtime.
            let _retired = self.workers.clone().acquire_many_owned(64).await;
        })
        .await;
    }
}
impl Drop for WireMirrorRegistry {
    fn drop(&mut self) {
        self.close();
    }
}
struct Worker {
    entry: Arc<Entry>,
    local: Weak<dyn LocalLookup>,
    remote: Weak<crate::RemoteActorSystem>,
    receiver: mpsc::Receiver<Job>,
    active: Option<Job>,
}
impl Worker {
    async fn run(mut self) {
        loop {
            self.active = tokio::select! {
                biased;
                _ = self.entry.cancel.cancelled() => break,
                job = self.receiver.recv() => job,
            };
            let Some(job) = self.active.as_mut() else {
                break;
            };
            if let Some(gate) = self.entry.playback.get() {
                let held = tokio::select! {
                    biased;
                    _ = self.entry.cancel.cancelled() => break,
                    held = gate.before_dispatch(&job.type_key, job.payload.len()) => held,
                };
                job.deadline += held.saturating_sub(job.held_at_offer);
            }
            let cleanup = Cleanup::default();
            let _panic_receipt = PanicReceipt {
                cleanup: &cleanup,
                counters: &self.entry.counters,
            };
            let outcome = parrot_api::trace::scope(job.context.clone(), async {
                // A ready target can otherwise win before Tokio's timer driver
                // observes a deadline expired by synchronous encoding/blocking.
                if let Some(outcome) = self.entry.interruption(job.deadline) { return outcome; }
                tokio::select! {
                    biased;
                    _ = self.entry.cancel.cancelled() => Outcome::Cancelled,
                    _ = tokio::time::sleep_until(job.deadline) => Outcome::TimedOut,
                    outcome = deliver(&self.local, &self.remote, &self.entry, job, &cleanup) => outcome,
                }
            }).await;
            let counter = match outcome {
                Outcome::Cancelled => &self.entry.counters.cancelled,
                Outcome::TimedOut => &self.entry.counters.timed_out,
                Outcome::Delivered => &self.entry.counters.delivered,
                Outcome::Failed => &self.entry.counters.failed,
            };
            counter.fetch_add(1, Ordering::Relaxed);
            self.active.take();
        }
    }
}
enum Outcome {
    Delivered,
    Failed,
    TimedOut,
    Cancelled,
}
struct PanicReceipt<'a> {
    cleanup: &'a Cleanup,
    counters: &'a Counters,
}
impl Drop for PanicReceipt<'_> {
    fn drop(&mut self) {
        if self.cleanup.failed() {
            self.counters
                .panicked_attempts
                .fetch_add(1, Ordering::Relaxed);
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.entry.admission.lock().unwrap().closed = true;
        let cleanup = Cleanup::default();
        let _ = cleanup.call(|| self.entry.cancel.cancel());
        let _ = cleanup.call(|| self.receiver.close());
        if let Some(job) = self.active.take() {
            self.entry
                .counters
                .cancelled
                .fetch_add(1, Ordering::Relaxed);
            cleanup.dispose(job);
        }
        while let Ok(job) = self.receiver.try_recv() {
            self.entry
                .counters
                .cancelled
                .fetch_add(1, Ordering::Relaxed);
            cleanup.dispose(job);
        }
        self.entry.admission.lock().unwrap().worker_done = true;
        self.entry.finish();
    }
}
async fn deliver(
    local: &Weak<dyn LocalLookup>,
    remote: &Weak<crate::RemoteActorSystem>,
    entry: &Entry,
    job: &Job,
    cleanup: &Cleanup,
) -> Outcome {
    let path = &entry.policy.shadow_path;
    let path_attempt = if let Some(stream) = &entry.path_stream {
        let Some(system) = remote.upgrade() else {
            return Outcome::Failed;
        };
        let cid = system.callbacks.next_cid();
        drop(system);
        if let Err(error) = stream.dispatch(cid, &job.type_key, &job.payload).await {
            tracing::warn!(%error, cid, "mirror path dispatch could not be persisted");
            return Outcome::Failed;
        }
        Some((stream, cid))
    } else {
        None
    };
    if entry.instance.is_some() || remote_shadow(path).is_some() {
        let Some(system) = remote.upgrade() else {
            return Outcome::Failed;
        };
        let slot = split_session(path).map(|(slot, _)| slot);
        let dispatch = if let (Some(journal), Some(source_session), Some(slot), Some(address)) = (
            &system.ingress.mirror_dispatch,
            entry.source_session,
            slot,
            &entry.instance,
        ) {
            let scope = crate::mirror_control::target_journal::Scope {
                slot,
                target: crate::mirror_control::MirrorTarget {
                    source: system.config.node_id.clone(),
                    source_session,
                    address: address.clone(),
                },
            };
            let cid = system.callbacks.next_cid();
            if let Err(error) = journal
                .begin(&scope, cid, &job.type_key, &job.payload)
                .await
            {
                tracing::warn!(%error, cid, "mirror dispatch intent could not be persisted");
                return Outcome::Failed;
            }
            Some((scope, cid))
        } else {
            None
        };
        if let Some(address) = entry
            .instance
            .as_ref()
            .filter(|a| a.node == system.config.node_id)
        {
            let Some(_permit) = slot.and_then(|slot| {
                system
                    .ingress
                    .mirror_targets
                    .admit_local(slot, address, entry.source_session)
            }) else {
                return Outcome::Failed;
            };
            let journal = system.ingress.mirror_targets.journal.clone();
            drop(system);
            let receipt = dispatch.as_ref().zip(journal.as_ref());
            if let Some(((scope, cid), journal)) = receipt {
                if let Err(error) = journal
                    .begin(scope, *cid, &job.type_key, &job.payload)
                    .await
                {
                    tracing::warn!(%error, cid, "local mirror intent could not be persisted");
                    return Outcome::Failed;
                }
            }
            let result = deliver_local(local, entry, job, cleanup, Some(address), None).await;
            if let (Outcome::Delivered, Some(((scope, cid), journal))) = (&result, receipt) {
                if let Err(error) = journal.admit(scope, *cid).await {
                    tracing::warn!(%error, cid, "local mirror admission could not be persisted");
                    return Outcome::Failed;
                }
            }
            return result;
        }
        let target = match &entry.instance {
            Some(address) => system
                .component_peer(&address.node)
                .and_then(|peer| peer.connect_shadow(address)),
            None => system.shadow_ref(path),
        };
        let Ok(target) = target else {
            return Outcome::Failed;
        };
        // The reference retains only a weak system. A policy cannot keep its
        // owning node alive, and encoded payloads require no source-side codec.
        drop(system);
        let result = target
            .deliver_shadow_before(
                &job.type_key,
                &job.payload,
                job.deadline,
                slot,
                entry.track_remote_mailbox,
                dispatch
                    .map(|(_, cid)| (cid, None))
                    .or_else(|| path_attempt.map(|(stream, cid)| (cid, Some(stream)))),
            )
            .await;
        return match result {
            Ok((drained, mailbox)) => {
                if entry.track_remote_mailbox && !drained {
                    entry.admission.lock().unwrap().unconfirmed_remote_path = true;
                }
                if let Some((stream, cid)) = path_attempt {
                    if let Err(error) = stream.admission(cid, drained, mailbox).await {
                        tracing::warn!(%error, cid, "mirror path reply could not be persisted");
                        return Outcome::Failed;
                    }
                }
                Outcome::Delivered
            }
            Err(error) => {
                cleanup.dispose(error);
                Outcome::Failed
            }
        };
    }
    let result = deliver_local(local, entry, job, cleanup, None, path_attempt).await;
    if let (Outcome::Delivered, Some((stream, cid))) = (&result, path_attempt) {
        if let Err(error) = stream.local_admit(cid).await {
            tracing::warn!(%error,cid,"local target admission could not be persisted");
            return Outcome::Failed;
        }
        if let Err(error) = stream.admission(cid, false, None).await {
            tracing::warn!(%error, cid, "local path admission could not be persisted");
            return Outcome::Failed;
        }
    }
    result
}

async fn deliver_local(
    local: &Weak<dyn LocalLookup>,
    entry: &Entry,
    job: &Job,
    cleanup: &Cleanup,
    instance: Option<&ComponentAddress>,
    path_attempt: Option<(&crate::mirror_control::path_journal::PathStream, u64)>,
) -> Outcome {
    let path = instance.map_or(entry.policy.shadow_path.as_str(), |a| a.path.as_str());
    let Some(local) = local.upgrade() else {
        return Outcome::Failed;
    };
    let local = cleanup.owned(local);
    // Local shadows and remote shadow ingress both reject forwarding aliases.
    if !matches!(
        cleanup.call(|| local.value().forwarding_target(path)),
        Ok(None)
    ) {
        return Outcome::Failed;
    }
    let target = match unwind::run(cleanup, || match instance {
        Some(address) => {
            local
                .value()
                .lookup_component(&address.component, address.generation, path)
        }
        None => local.value().lookup(path),
    })
    .await
    {
        Ok(Some(target)) => cleanup.owned(target),
        _ => return Outcome::Failed,
    };
    if cleanup.failed() {
        return Outcome::Failed;
    }
    // Keep the inbound gate on the resolved reference. Actors without an ID
    // receive through the assembly's captured, admission-checked reference.
    let target = if let Some(owner) = &entry.owners.target {
        match cleanup.call(|| owner.mailbox_id()) {
            Ok(Some(id)) => {
                if cleanup.call(|| target.value().mailbox_id()) != Ok(Some(id)) {
                    return Outcome::Failed;
                }
                target
            }
            Ok(None) => match cleanup.call(|| owner.clone_boxed()) {
                Ok(bound) => cleanup.owned(bound),
                Err(()) => return Outcome::Failed,
            },
            Err(()) => return Outcome::Failed,
        }
    } else {
        target
    };
    if let Some(outcome) = entry.interruption(job.deadline) {
        return outcome;
    }
    let decoded = match cleanup
        .call(|| CodecRegistry::global().decode_incoming(&job.type_key, &job.payload))
    {
        Ok(Ok(message)) => message,
        _ => return Outcome::Failed,
    };
    let mut decoded = cleanup.owned(decoded);
    // A synchronous lookup or decoder can return after retirement or expiry
    // without yielding to the worker's select. Check before admitting the TELL.
    if let Some(outcome) = entry.interruption(job.deadline) {
        return outcome;
    }
    if instance.is_none() {
        let mailbox =
            entry
                .path_mailboxes
                .capture(local.value().as_ref(), path, target.value().as_ref());
        if let (Some((stream, cid)), Some(mailbox)) = (path_attempt, mailbox) {
            if let Err(error) = stream.resolved(cid, mailbox).await {
                tracing::warn!(%error, cid, "local path mailbox identity could not be persisted");
                return Outcome::Failed;
            }
        }
        if let Some((stream, cid)) = path_attempt {
            if let Err(error) = stream
                .local_begin(cid, &job.type_key, &job.payload, mailbox)
                .await
            {
                tracing::warn!(%error,cid,"local target path intent could not be persisted");
                return Outcome::Failed;
            }
        }
        if let Some(outcome) = entry.interruption(job.deadline) {
            return outcome;
        }
    }
    let outcome = unwind::run(cleanup, || target.value().deliver(decoded.take())).await;
    match outcome {
        Ok(Ok(())) => Outcome::Delivered,
        Ok(Err(error)) => {
            cleanup.dispose(error);
            Outcome::Failed
        }
        Err(()) => Outcome::Failed,
    }
}
