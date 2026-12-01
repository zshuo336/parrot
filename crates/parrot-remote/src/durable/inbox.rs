//! Atomic state + dedup snapshots, owned by one bounded storage worker.
use super::timing::{Phase, TARGET};
use super::{crc32, open_regular, sync_dir, DurableEnvelope, OpenKind, WalOwner};
use bytes::Bytes;
use std::{
    collections::BTreeMap,
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod migration_tests;
mod snapshot;
pub mod transfer;
mod unwind;
use unwind::{drop_catching, Transition};

#[derive(Debug, Clone, thiserror::Error)]
pub enum InboxError {
    #[error("invalid inbox input: {0}")]
    Invalid(String),
    #[error("inbox resource budget exhausted")]
    Capacity,
    #[error("inbox expects sequence {expected}, got {received}")]
    Gap { expected: u64, received: u64 },
    #[error("inbox business transition failed: {0}")]
    Business(String),
    #[error("inbox storage failed: {0}")]
    Storage(String),
    #[error("inbox closed")]
    Closed,
    #[error("inbox worker panicked")]
    Panicked,
}
/// Success certifies durable completion for this exact envelope. Implementations
/// must atomically persist business state and dedup, or use durable idempotency.
#[async_trait::async_trait]
pub trait DurableReceiver: Send + Sync + 'static {
    async fn receive(&self, message: DurableEnvelope) -> Result<(), InboxError>;
}
#[derive(Debug, Clone, Copy)]
pub struct InboxLimits {
    pub max_state_bytes: usize,
    pub max_snapshot_bytes: usize,
    pub max_streams: usize,
    pub max_stream_bytes: usize,
    pub command_capacity: usize,
    pub command_bytes: u32,
}
impl Default for InboxLimits {
    fn default() -> Self {
        Self {
            max_state_bytes: 1024 * 1024,
            max_snapshot_bytes: 4 * 1024 * 1024,
            max_streams: 4096,
            max_stream_bytes: 1024 * 1024,
            command_capacity: 256,
            command_bytes: 16 * 1024 * 1024,
        }
    }
}
impl InboxLimits {
    fn validate(self) -> Result<(), InboxError> {
        if [
            self.max_state_bytes,
            self.max_snapshot_bytes,
            self.max_streams,
            self.max_stream_bytes,
            self.command_capacity,
            self.command_bytes as usize,
        ]
        .into_iter()
        .any(|n| n == 0 || n > Semaphore::MAX_PERMITS)
            || self.max_snapshot_bytes > 16 * 1024 * 1024
            || self.max_state_bytes > self.max_snapshot_bytes
        {
            return Err(InboxError::Invalid("invalid limits".into()));
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Default)]
pub struct InboxSnapshot {
    pub state: Bytes,
    pub revision: u64,
    pub streams: usize,
    /// Streams fenced at their final committed watermark, retained across restarts.
    pub retired_streams: usize,
    pub closed: bool,
    pub terminal_error: Option<InboxError>,
}
/// A handler's opt-in upgrade for explicitly recognized older business state.
/// Both functions must be pure. A successful validation identifies the current
/// format, including on restart after an uncertain migration write.
#[derive(Clone, Copy)]
pub struct InboxStateMigration {
    pub validate: fn(&[u8]) -> Result<(), String>,
    pub convert: fn(&[u8]) -> Result<Bytes, String>,
}
impl InboxStateMigration {
    /// Convert an existing idle inbox without serving it or executing a queued
    /// business transition. Returns the durable delivery revision, unchanged by
    /// conversion. This performs blocking file I/O and runs the supplied codec.
    pub fn migrate_existing(
        self,
        directory: &Path,
        node: &str,
        path: &str,
        limits: InboxLimits,
    ) -> Result<u64, InboxError> {
        limits.validate()?;
        let (mut store, pending) =
            Store::open(directory.into(), node.into(), path.into(), None, limits)?;
        if pending.is_some() {
            return Err(InboxError::Invalid(
                "settle the admitted message before offline migration".into(),
            ));
        }
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            store.migrate_state(self, false)
        })) {
            Ok(result) => result?,
            Err(payload) => {
                drop_catching(payload);
                return Err(InboxError::Panicked);
            }
        }
        Ok(store.saved.revision)
    }
}
struct Delivery {
    message: DurableEnvelope,
    span: tracing::Span,
    context: Option<parrot_api::trace::TraceContext>,
    queued: Phase,
    _budget: OwnedSemaphorePermit,
    accepted: oneshot::Sender<Result<(), InboxError>>,
    reply: oneshot::Sender<Result<(), InboxError>>,
}
/// Trusted receiver-side instruction. The exact final sequence is a
/// precondition, so an operator cannot accidentally acknowledge unseen work.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamRetirement {
    pub source: String,
    pub session: String,
    pub through: u64,
}
impl StreamRetirement {
    pub fn validate(&self) -> Result<(), InboxError> {
        if !valid_stream(&self.source, &self.session, self.through) {
            return Err(InboxError::Invalid(
                "invalid retirement identity or watermark".into(),
            ));
        }
        Ok(())
    }
}
fn valid_stream(source: &str, session: &str, through: u64) -> bool {
    source.len() <= 1024
        && parrot_config::endpoint::validate_node_id(source).is_ok()
        && !session.is_empty()
        && session.len() <= 1024
        && !session.contains('\0')
        && through != 0
}
enum Command {
    Deliver(Box<Delivery>),
    Retire {
        streams: Vec<StreamRetirement>,
        _budget: OwnedSemaphorePermit,
        reply: oneshot::Sender<Result<(), InboxError>>,
    },
}
/// A durable local admission. The business transition can still reject the input.
pub struct InboxCompletion(oneshot::Receiver<Result<(), InboxError>>);
impl InboxCompletion {
    /// Dropping this waiter does not revoke admission.
    pub async fn completed(self) -> Result<(), InboxError> {
        self.0.await.map_err(|_| InboxError::Closed)?
    }
}
#[derive(Clone)]
pub struct InboxHandle {
    tx: mpsc::Sender<Command>,
    budget: Arc<Semaphore>,
    status: watch::Receiver<InboxSnapshot>,
    stop: CancellationToken,
    pid: u32,
}
impl InboxHandle {
    fn reserve(
        &self,
        size: u32,
    ) -> Result<(mpsc::Permit<'_, Command>, OwnedSemaphorePermit), InboxError> {
        if self.pid != std::process::id() || self.stop.is_cancelled() {
            return Err(InboxError::Closed);
        }
        let permit = self.tx.try_reserve().map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => InboxError::Capacity,
            mpsc::error::TrySendError::Closed(_) => InboxError::Closed,
        })?;
        let budget = self
            .budget
            .clone()
            .try_acquire_many_owned(size)
            .map_err(|_| InboxError::Capacity)?;
        Ok((permit, budget))
    }

    /// Fence every listed stream atomically. Repeating the same final watermarks
    /// is idempotent. A mismatched watermark or exhausted archive leaves all
    /// streams unchanged. Cancelled callers may retry the same request.
    pub async fn retire_streams(&self, streams: &[StreamRetirement]) -> Result<(), InboxError> {
        let mut size = 0u32;
        for stream in streams {
            stream.validate()?;
            size = size
                .checked_add(
                    (std::mem::size_of::<StreamRetirement>()
                        + stream.source.len()
                        + stream.session.len()) as u32,
                )
                .ok_or(InboxError::Capacity)?;
        }
        let (permit, budget) = self.reserve(size)?;
        let (reply, result) = oneshot::channel();
        permit.send(Command::Retire {
            streams: streams.to_vec(),
            _budget: budget,
            reply,
        });
        result.await.map_err(|_| InboxError::Closed)?
    }

    /// A cheap immutable view. Callers retaining old views own their memory.
    pub fn snapshot(&self) -> InboxSnapshot {
        self.status.borrow().clone()
    }
    /// Trusted local submission. Network callers must pass through ingress, which
    /// authenticates source/relay identities. Cancellation after processing starts
    /// does not cancel the atomic transaction; retry the same identity/sequence.
    pub fn apply(
        &self,
        message: DurableEnvelope,
    ) -> impl std::future::Future<Output = Result<(), InboxError>> + '_ {
        let acceptance = self.accept(message);
        async move { acceptance.await?.completed().await }
    }

    /// Wait until this inbox owns a recoverable copy or already has a committed
    /// watermark for this sequence. Only completion authorizes a wire receipt.
    pub fn accept(
        &self,
        message: DurableEnvelope,
    ) -> impl std::future::Future<Output = Result<InboxCompletion, InboxError>> + '_ {
        parrot_api::trace::capture(async move {
            if self.pid != std::process::id() || self.stop.is_cancelled() {
                return Err(InboxError::Closed);
            }
            message.validate().map_err(InboxError::Invalid)?;
            let size = u32::try_from(message.encoded_len().map_err(InboxError::Invalid)?)
                .map_err(|_| InboxError::Capacity)?;
            let (permit, budget) = self.reserve(size)?;
            let message = DurableEnvelope {
                payload: Bytes::copy_from_slice(&message.payload),
                ..message
            };
            let (accepted, admission) = oneshot::channel();
            let (tx, rx) = oneshot::channel();
            let span = tracing::trace_span!(target: TARGET, "inbox.request",
            source = %message.source, session = %message.session,
            receiver = %message.receiver, path = %message.path, sequence = message.sequence);
            let queued = Phase::new(span.clone(), "inbox.queue");
            permit.send(Command::Deliver(Box::new(Delivery {
                message,
                context: parrot_api::trace::TraceContext::current(),
                span,
                queued,
                _budget: budget,
                accepted,
                reply: tx,
            })));
            admission.await.map_err(|_| {
                self.status
                    .borrow()
                    .terminal_error
                    .clone()
                    .unwrap_or(InboxError::Closed)
            })??;
            Ok(InboxCompletion(rx))
        })
    }
}
#[async_trait::async_trait]
impl DurableReceiver for InboxHandle {
    async fn receive(&self, message: DurableEnvelope) -> Result<(), InboxError> {
        self.apply(message).await
    }
}

/// Transitions return the complete next state. They must have no external side
/// effects: only returned state and stream watermarks participate in the commit.
/// One owned thread performs all file I/O and calls transitions serially.
pub struct TransactionalInbox {
    binding: (String, String),
    handle: InboxHandle,
    worker: Option<std::thread::JoinHandle<()>>,
    join_failed: bool,
}
impl TransactionalInbox {
    /// Receiver identity and local path validated while opening the snapshot.
    pub fn binding(&self) -> (&str, &str) {
        (&self.binding.0, &self.binding.1)
    }

    pub fn open<'a, F>(
        directory: impl Into<PathBuf> + 'a,
        node: &'a str,
        path: &'a str,
        initial: Bytes,
        limits: InboxLimits,
        transition: F,
    ) -> impl std::future::Future<Output = Result<Self, InboxError>> + 'a
    where
        F: Fn(&[u8], &DurableEnvelope) -> Result<Bytes, String> + Send + 'static,
    {
        Self::open_with_migration(directory, node, path, initial, limits, None, transition)
    }

    /// Upgrade committed state under the same owner lock as message recovery,
    /// before the inbox is published. An admitted message in the older schema
    /// must first be settled by a handler that can interpret that state.
    pub fn open_with_migration<'a, F>(
        directory: impl Into<PathBuf> + 'a,
        node: &'a str,
        path: &'a str,
        initial: Bytes,
        limits: InboxLimits,
        migration: Option<InboxStateMigration>,
        transition: F,
    ) -> impl std::future::Future<Output = Result<Self, InboxError>> + 'a
    where
        F: Fn(&[u8], &DurableEnvelope) -> Result<Bytes, String> + Send + 'static,
    {
        // Take protected ownership before returning a future: cancellation before
        // its first poll must not run an unguarded user callback destructor.
        let mut transition = Transition::new(transition);
        parrot_api::trace::capture(async move {
            limits.validate()?;
            parrot_config::endpoint::validate_node_id(node).map_err(InboxError::Invalid)?;
            if node.len() > 1024
                || !path.starts_with('/')
                || path.len() > 4096
                || path.contains('\0')
                || initial.len() > limits.max_state_bytes
            {
                return Err(InboxError::Invalid(
                    "invalid receiver identity or initial state".into(),
                ));
            }
            let (node, path, directory) = (node.to_owned(), path.to_owned(), directory.into());
            let binding = (node.clone(), path.clone());
            let initial = Bytes::copy_from_slice(&initial);
            let runtime = tokio::runtime::Handle::try_current()
                .map_err(|e| InboxError::Invalid(e.to_string()))?;
            let (tx, mut rx) = mpsc::channel::<Command>(limits.command_capacity);
            let (status_tx, status) = watch::channel(InboxSnapshot::default());
            let stop = CancellationToken::new();
            let handle = InboxHandle {
                tx,
                budget: Arc::new(Semaphore::new(limits.command_bytes as usize)),
                status,
                stop: stop.clone(),
                pid: std::process::id(),
            };
            let (ready_tx, ready_rx) = oneshot::channel();
            let worker = std::thread::Builder::new()
                .name("parrot-inbox".into())
                .spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        if let Some(schema) = migration {
                            (schema.validate)(&initial).map_err(InboxError::Invalid)?;
                        }
                        let (mut store, pending) =
                            Store::open(directory, node, path, Some(initial), limits)?;
                        if let Some(schema) = migration {
                            store.migrate_state(schema, pending.is_some())?;
                        }
                        if let Some(pending) = pending {
                            let saved = store.prepare(&pending.message)?.ok_or_else(|| {
                                InboxError::Storage("pending sequence already committed".into())
                            })?;
                            parrot_api::trace::in_scope(pending.context, || {
                                store.commit(saved, &pending.message, transition.value())
                            })?;
                        }
                        status_tx.send_replace(store.view());
                        let _ = ready_tx.send(());
                        loop {
                            let cmd = runtime.block_on(async {
                                tokio::select! {
                                    biased;
                                    _ = stop.cancelled() => None,
                                    cmd = rx.recv() => cmd,
                                }
                            });
                            let Some(command) = cmd else {
                                break;
                            };
                            let (result, reply) = match command {
                                Command::Deliver(cmd) => {
                                    let cmd = *cmd;
                                    if cmd.accepted.is_closed() {
                                        continue;
                                    }
                                    cmd.queued.finish(true);
                                    let timing = Phase::new(cmd.span.clone(), "inbox.transaction");
                                    let result = parrot_api::trace::in_scope(cmd.context, || {
                                        cmd.span.in_scope(|| {
                                            store.process(
                                                &cmd.message,
                                                cmd.accepted,
                                                transition.value(),
                                            )
                                        })
                                    });
                                    timing.finish(result.is_ok());
                                    (result, cmd.reply)
                                }
                                Command::Retire {
                                    streams,
                                    _budget,
                                    reply,
                                } => (store.retire(&streams), reply),
                            };
                            let fatal = matches!(&result, Err(InboxError::Storage(_)));
                            if result.is_ok() {
                                status_tx.send_replace(store.view());
                            }
                            let _ = reply.send(result.clone());
                            if fatal {
                                return result;
                            }
                        }
                        Ok(())
                    }));
                    let mut result = match result {
                        Ok(result) => result,
                        Err(payload) => {
                            drop_catching(payload);
                            Err(InboxError::Panicked)
                        }
                    };
                    // A successful shutdown includes retiring the user's closure.
                    // Publish closure only after this independent unwind boundary.
                    if !transition.retire() && result.is_ok() {
                        result = Err(InboxError::Panicked);
                    }
                    stop.cancel();
                    status_tx.send_modify(|s| {
                        s.closed = true;
                        s.terminal_error = result.err();
                    });
                })
                .map_err(|e| InboxError::Storage(e.to_string()))?;
            let mut inbox = Self {
                binding,
                handle,
                worker: Some(worker),
                join_failed: false,
            };
            if ready_rx.await.is_err() {
                inbox.wait_closed().await;
                inbox.join();
                return Err(inbox.handle.snapshot().terminal_error.unwrap_or(
                    if inbox.join_failed {
                        InboxError::Panicked
                    } else {
                        InboxError::Closed
                    },
                ));
            }
            Ok(inbox)
        })
    }
    pub fn handle(&self) -> InboxHandle {
        self.handle.clone()
    }
    pub async fn close(&mut self) -> Result<(), InboxError> {
        if self.handle.pid != std::process::id() {
            return Err(InboxError::Closed);
        }
        self.handle.stop.cancel();
        self.wait_closed().await;
        self.join();
        let state = self.handle.snapshot();
        if let Some(error) = state.terminal_error {
            Err(error)
        } else if self.join_failed || !state.closed {
            Err(InboxError::Panicked)
        } else {
            Ok(())
        }
    }
    async fn wait_closed(&self) {
        let mut rx = self.handle.status.clone();
        while !rx.borrow_and_update().closed {
            if rx.changed().await.is_err() {
                break;
            }
        }
    }
    fn join(&mut self) {
        if let Some(worker) = self.worker.take() {
            if self.handle.pid == std::process::id() {
                if let Err(payload) = worker.join() {
                    self.join_failed = true;
                    drop_catching(payload);
                }
            }
        }
    }
}
impl Drop for TransactionalInbox {
    fn drop(&mut self) {
        if self.handle.pid == std::process::id() {
            self.handle.stop.cancel();
            self.join();
        }
    }
}

type Watermarks = BTreeMap<(String, String), u64>;
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Saved {
    version: u8,
    node: String,
    path: String,
    revision: u64,
    state: Bytes,
    // Ordered serialization gives a canonical snapshot independent of hash seeds.
    streams: Watermarks,
    // Version 2 appends this map after the v1 fields. Ordinary business
    // transitions share the immutable archive when preparing their next state.
    #[serde(skip)]
    retired: Arc<Watermarks>,
}
struct Store {
    directory: PathBuf,
    saved: Saved,
    limits: InboxLimits,
    owner: WalOwner,
}
const INITIALIZING: &[u8] = b"PINBOX-INIT1";

fn inbox_owner(directory: &Path, main: &Path) -> Result<WalOwner, InboxError> {
    let lock = directory.join(".parrot-inbox.lock");
    let file = match std::fs::symlink_metadata(&lock) {
        Ok(_) => open_regular(&lock, OpenKind::Lock).map_err(InboxError::Storage)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Publish the complete marker atomically. An empty lock denotes a
            // committed inbox, including directories written by older versions.
            let mut temp = tempfile::NamedTempFile::new_in(directory).map_err(storage)?;
            match std::fs::symlink_metadata(main) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    temp.write_all(INITIALIZING).map_err(storage)?;
                    temp.rewind().map_err(storage)?;
                }
                Err(e) => return Err(storage(e)),
            }
            temp.as_file().sync_all().map_err(storage)?;
            match temp.persist_noclobber(&lock) {
                Ok(file) => file,
                Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    open_regular(&lock, OpenKind::Lock).map_err(InboxError::Storage)?
                }
                Err(e) => return Err(storage(e.error)),
            }
        }
        Err(e) => return Err(storage(e)),
    };
    file.try_lock()
        .map_err(|e| InboxError::Storage(format!("inbox owner lock: {e}")))?;
    Ok(WalOwner {
        file,
        pid: std::process::id(),
    })
}

impl Store {
    fn migrate_state(
        &mut self,
        schema: InboxStateMigration,
        pending: bool,
    ) -> Result<(), InboxError> {
        if (schema.validate)(&self.saved.state).is_ok() {
            return Ok(());
        }
        if pending {
            return Err(InboxError::Invalid(
                "recover the admitted message with its previous handler before migration".into(),
            ));
        }
        let state = (schema.convert)(&self.saved.state).map_err(InboxError::Invalid)?;
        if state.len() > self.limits.max_state_bytes {
            return Err(InboxError::Capacity);
        }
        (schema.validate)(&state).map_err(InboxError::Invalid)?;
        let mut saved = self.saved.clone();
        saved.state = Bytes::copy_from_slice(&state);
        self.write(&saved, snapshot::Write::Migrate)?;
        self.saved = saved;
        Ok(())
    }

    fn open(
        directory: PathBuf,
        node: String,
        path: String,
        initial: Option<Bytes>,
        limits: InboxLimits,
    ) -> Result<(Self, Option<snapshot::Pending>), InboxError> {
        let main = directory.join("inbox.state");
        if initial.is_some() {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(&directory).map_err(storage)?;
        } else {
            // Do not create a lock/initialization marker for an absent inbox.
            std::fs::symlink_metadata(&main).map_err(storage)?;
        }
        let owner = inbox_owner(&directory, &main)?;
        let mut marker = Vec::new();
        (&owner.file)
            .take(INITIALIZING.len() as u64 + 1)
            .read_to_end(&mut marker)
            .map_err(storage)?;
        if !marker.is_empty() && marker != INITIALIZING {
            return Err(InboxError::Storage(
                "invalid inbox initialization marker".into(),
            ));
        }
        let next = directory.join("inbox.next");
        let (saved, pending, recovered) = match std::fs::symlink_metadata(&main) {
            Ok(_) => {
                let file = open_regular(&main, OpenKind::Read).map_err(InboxError::Storage)?;
                let (bytes, pending) = snapshot::read(file, limits)?;
                let saved = snapshot::decode_state(&bytes, limits)?;
                if saved.node != node || saved.path != path {
                    return Err(InboxError::Invalid(
                        "saved receiver binding mismatch".into(),
                    ));
                }
                (saved, pending, true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let initial = initial
                    .ok_or_else(|| InboxError::Storage("missing existing inbox snapshot".into()))?;
                if marker != INITIALIZING {
                    return Err(InboxError::Storage(
                        "missing committed snapshot; restore inbox.state".into(),
                    ));
                }
                match std::fs::symlink_metadata(&next) {
                    Ok(_) => {
                        return Err(InboxError::Storage(
                            "incomplete initial snapshot; refusing reset".into(),
                        ))
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(storage(e)),
                }
                (
                    Saved {
                        version: 1,
                        node,
                        path,
                        revision: 0,
                        state: initial,
                        streams: BTreeMap::new(),
                        retired: Arc::default(),
                    },
                    None,
                    false,
                )
            }
            Err(e) => return Err(storage(e)),
        };
        let store = Self {
            directory,
            saved,
            limits,
            owner,
        };
        store.validate(&store.saved)?;
        store.validate_streams(&store.saved.retired)?;
        if store
            .saved
            .retired
            .keys()
            .any(|key| store.saved.streams.contains_key(key))
        {
            return Err(InboxError::Storage("stream both retired and active".into()));
        }
        if recovered {
            // Only a validated committed snapshot permits dropping an abandoned
            // pre-rename temporary. Never follow a substituted special file.
            match std::fs::symlink_metadata(&next) {
                Ok(_) => {
                    drop(open_regular(&next, OpenKind::Read).map_err(InboxError::Storage)?);
                    std::fs::remove_file(&next).map_err(storage)?;
                    sync_dir(&store.directory).map_err(InboxError::Storage)?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(storage(e)),
            }
            // A previous writer may have renamed successfully but failed the
            // directory sync. Re-establish durability before acknowledging a
            // recovered duplicate, even if no new transaction is necessary.
            open_regular(&main, OpenKind::Read)
                .map_err(InboxError::Storage)?
                .sync_all()
                .map_err(storage)?;
            sync_dir(&store.directory).map_err(InboxError::Storage)?;
        } else {
            store.write(&store.saved, snapshot::Write::Commit)?;
        }
        // Publish the committed lock format only after the snapshot and its
        // directory entry are durable. Re-sync on recovery after any sync error.
        if !recovered || !marker.is_empty() {
            store.owner.file.set_len(0).map_err(storage)?;
        }
        store.owner.file.sync_all().map_err(storage)?;
        Ok((store, pending))
    }
    fn validate(&self, saved: &Saved) -> Result<(), InboxError> {
        if saved.state.len() > self.limits.max_state_bytes {
            return Err(InboxError::Capacity);
        }
        self.validate_streams(&saved.streams)
    }
    fn validate_streams(&self, streams: &Watermarks) -> Result<(), InboxError> {
        if streams.len() > self.limits.max_streams {
            return Err(InboxError::Capacity);
        }
        let mut size = 0usize;
        for ((source, session), seq) in streams {
            if !valid_stream(source, session, *seq) {
                return Err(InboxError::Storage("invalid saved stream identity".into()));
            }
            size = size
                .checked_add(source.len() + session.len())
                .ok_or(InboxError::Capacity)?;
        }
        if size > self.limits.max_stream_bytes {
            return Err(InboxError::Capacity);
        }
        Ok(())
    }
    fn view(&self) -> InboxSnapshot {
        InboxSnapshot {
            state: self.saved.state.clone(),
            revision: self.saved.revision,
            streams: self.saved.streams.len(),
            retired_streams: self.saved.retired.len(),
            ..Default::default()
        }
    }
    fn retire(&mut self, streams: &[StreamRetirement]) -> Result<(), InboxError> {
        let mut next = None;
        for stream in streams {
            let key = (stream.source.clone(), stream.session.clone());
            let saved = next.as_ref().unwrap_or(&self.saved);
            if saved.retired.get(&key) == Some(&stream.through) {
                continue;
            }
            if saved.streams.get(&key) != Some(&stream.through) {
                return Err(InboxError::Invalid(
                    "retirement requires the exact committed stream watermark".into(),
                ));
            }
            let saved = next.get_or_insert_with(|| self.saved.clone());
            saved.version = 2;
            saved.streams.remove(&key);
            Arc::make_mut(&mut saved.retired).insert(key, stream.through);
        }
        if let Some(saved) = next {
            self.validate_streams(&saved.retired)?;
            self.write(&saved, snapshot::Write::Retire)?;
            self.saved = saved;
        }
        Ok(())
    }
    fn prepare(&self, message: &DurableEnvelope) -> Result<Option<Saved>, InboxError> {
        if message.receiver != self.saved.node || message.path != self.saved.path {
            return Err(InboxError::Invalid("receiver binding mismatch".into()));
        }
        let key = (message.source.clone(), message.session.clone());
        if let Some(&through) = self.saved.retired.get(&key) {
            if message.sequence <= through {
                return Ok(None);
            }
            return Err(InboxError::Invalid(format!(
                "stream retired at sequence {through}"
            )));
        }
        let watermark = self.saved.streams.get(&key).copied().unwrap_or(0);
        if message.sequence <= watermark {
            return Ok(None);
        }
        let next = watermark
            .checked_add(1)
            .ok_or_else(|| InboxError::Invalid("stream exhausted".into()))?;
        if message.sequence != next {
            return Err(InboxError::Gap {
                expected: next,
                received: message.sequence,
            });
        }
        let mut saved = self.saved.clone();
        saved.streams.insert(key, message.sequence);
        self.validate(&saved)?;
        saved.revision = saved
            .revision
            .checked_add(1)
            .ok_or_else(|| InboxError::Invalid("revision exhausted".into()))?;
        Ok(Some(saved))
    }

    fn process<F>(
        &mut self,
        message: &DurableEnvelope,
        accepted: oneshot::Sender<Result<(), InboxError>>,
        transition: &F,
    ) -> Result<(), InboxError>
    where
        F: Fn(&[u8], &DurableEnvelope) -> Result<Bytes, String>,
    {
        let admission = self.prepare(message).and_then(|prepared| {
            if prepared.is_some() {
                self.write(&self.saved, snapshot::Write::Accept(message))?;
            }
            Ok(prepared)
        });
        let _ = accepted.send(admission.as_ref().map(|_| ()).map_err(Clone::clone));
        let Some(saved) = admission? else {
            return Ok(());
        };
        let result = self.commit(saved, message, transition);
        if matches!(&result, Err(InboxError::Business(_) | InboxError::Capacity)) {
            // Publish a live rejection only after releasing the durable slot.
            self.write(&self.saved, snapshot::Write::Reject)?;
        }
        result
    }

    fn commit<F>(
        &mut self,
        mut saved: Saved,
        message: &DurableEnvelope,
        transition: &F,
    ) -> Result<(), InboxError>
    where
        F: Fn(&[u8], &DurableEnvelope) -> Result<Bytes, String>,
    {
        // Only new, admissible transactions get a child record. Duplicates,
        // gaps and pre-transition budget rejection do not fabricate execution.
        let context = parrot_api::trace::TraceContext::current().map(|parent| parent.child());
        parrot_api::trace::in_scope(context, || {
            use parrot_api::trace::{SpanGuard, SpanKind, SpanStatus};
            let guard = SpanGuard::current(SpanKind::InboxTransaction, &message.path);
            let mut panicked = false;
            let result = (|| {
                saved.state = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    transition(&self.saved.state, message)
                })) {
                    Ok(result) => {
                        result.map_err(|e| InboxError::Business(e.chars().take(1024).collect()))?
                    }
                    Err(payload) => {
                        panicked = true;
                        drop_catching(payload);
                        return Err(InboxError::Business("transition panicked".into()));
                    }
                };
                self.validate(&saved)?;
                // Tight-copy user output to avoid retaining a huge sliced allocation.
                saved.state = Bytes::copy_from_slice(&saved.state);
                self.write(&saved, snapshot::Write::Commit)?;
                self.saved = saved;
                Ok(())
            })();
            guard.finish(if panicked {
                SpanStatus::Panicked
            } else if result.is_ok() {
                SpanStatus::Ok
            } else {
                SpanStatus::Error
            });
            result
        })
    }

    fn write(&self, saved: &Saved, operation: snapshot::Write<'_>) -> Result<(), InboxError> {
        let state = snapshot::encode_state(saved, self.limits)?;
        let (magic, body) = operation.encode(state)?;
        let (file_phase, dir_phase) = operation.phases();
        let next = self.directory.join("inbox.next");
        let mut file = open_regular(&next, OpenKind::New).map_err(InboxError::Storage)?;
        file.write_all(magic)
            .and_then(|_| file.write_all(&crc32(&body).to_le_bytes()))
            .and_then(|_| file.write_all(&body))
            .map_err(storage)?;
        let timing = Phase::new(tracing::Span::current(), file_phase);
        let result = file.sync_all().map_err(storage);
        timing.finish(result.is_ok());
        result?;
        std::fs::rename(next, self.directory.join("inbox.state")).map_err(storage)?;
        let timing = Phase::new(tracing::Span::current(), dir_phase);
        let result = sync_dir(&self.directory).map_err(InboxError::Storage);
        timing.finish(result.is_ok());
        result?;
        Ok(())
    }
}
fn storage(error: std::io::Error) -> InboxError {
    InboxError::Storage(error.to_string())
}
