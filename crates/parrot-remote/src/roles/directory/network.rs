//! An explicitly assembled Directory over authenticated Wire
//! ASK/REPLY. One disk thread owns Raft and the applied state; one bounded async
//! sender per peer reconnects and delivers its outbox. Queries are local reads.
use super::membership::{MembershipOperation, MembershipStatus, MembershipVersion};
use super::{
    DirCmd, DirEntry, DirQuery, DurableDirectory, DurableDirectoryError, DurableDirectoryProposal,
    DurableDirectoryStatus,
};
use crate::transport::FrameSender;
use crate::{
    raft::{RaftRpc, RealClock, Role},
    ErrCode, Frame, LocalLookup, NodeAddr, PeerAuthentication, RemoteActorSystem, RemoteConfig,
    RemoteSecurity, ReplyPayload,
};
use bytes::Bytes;
mod subscriptions;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{mpsc as sync, Arc},
    time::{Duration, Instant},
};
use subscriptions::Subscriptions;
use tokio::sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

#[cfg(test)]
mod diagnostic_contracts;
#[cfg(test)]
mod pending_contracts;

pub const RAFT_KEY: &str = "parrot:directory:raft#v1";
pub const RAFT_ACK_KEY: &str = "parrot:directory:raft-accepted#v1";
pub const RAFT_PATH: &str = "/_directory/raft/v1";
const MAX_RPC: usize = 4 * 1024 * 1024;
const COMMAND_BYTES: usize = 8 * 1024 * 1024;
const MAX_PEERS: usize = 16;
const READ_SLOTS: usize = 64;
const TICK: Duration = Duration::from_millis(20);

/// Shared timing configuration; its jitter window scales with election_ms.
pub use parrot_config::directory::DirectoryTiming;

pub struct DirectoryStorageOptions {
    pub automatic_snapshots: bool,
    pub initial_voters: Option<Vec<String>>,
}

/// Snapshot publication and membership settings applied before replaying the disk.
pub struct DirectoryReplicaOptions {
    pub initial_voters: Option<Vec<String>>,
    pub automatic_snapshots: bool,
    pub compressed_snapshots: bool,
}

#[derive(Debug, Clone, thiserror::Error, serde::Serialize, serde::Deserialize)]
pub enum NetworkDirectoryError {
    #[error("invalid Directory request/configuration: {0}")]
    Invalid(String),
    #[error("Directory is not leader (hint: {0:?})")]
    NotLeader(Option<String>),
    #[error("Directory peer not authorized")]
    Forbidden,
    #[error("Directory admission at capacity")]
    Capacity,
    #[error("Directory owner closed")]
    Closed,
    #[error("Directory operation failed: {0}")]
    Operation(String),
    #[error("Directory deadline elapsed; request may have committed")]
    Timeout,
}
impl NetworkDirectoryError {
    pub(crate) fn code(&self) -> ErrCode {
        match self {
            Self::Invalid(_) => ErrCode::ProtocolViolation,
            Self::Forbidden => ErrCode::Forbidden,
            Self::Capacity => ErrCode::Overloaded,
            Self::Closed => ErrCode::Stopped,
            Self::Operation(_) => ErrCode::CodecError,
            Self::NotLeader(_) => ErrCode::RouteUnreachable,
            Self::Timeout => ErrCode::Timeout,
        }
    }
}
type Result<T> = std::result::Result<T, NetworkDirectoryError>;
fn invalid(e: impl ToString) -> NetworkDirectoryError {
    NetworkDirectoryError::Invalid(e.to_string())
}
fn durable_error(e: DurableDirectoryError) -> NetworkDirectoryError {
    use crate::raft::RaftStorageError;
    match e {
        DurableDirectoryError::Storage(RaftStorageError::NotLeader(hint)) => {
            NetworkDirectoryError::NotLeader(hint)
        }
        DurableDirectoryError::Closed
        | DurableDirectoryError::Storage(RaftStorageError::Closed) => NetworkDirectoryError::Closed,
        DurableDirectoryError::Storage(RaftStorageError::Capacity)
        | DurableDirectoryError::Command(super::DirectoryApplyError::Capacity) => {
            NetworkDirectoryError::Capacity
        }
        DurableDirectoryError::Storage(RaftStorageError::Invalid(reason)) => invalid(reason),
        DurableDirectoryError::Command(e) => invalid(e),
        other => operation(other),
    }
}
fn operation(e: impl ToString) -> NetworkDirectoryError {
    NetworkDirectoryError::Operation(e.to_string())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct WireRpc {
    group: String,
    rpc: RaftRpc,
}
fn decode(bytes: &[u8], group: &str, peer: &str) -> Result<RaftRpc> {
    let wire: WireRpc = parrot_api::message::serde_remote_deserialize_with_limits(
        bytes,
        parrot_api::message::RemoteDecodeLimits {
            max_payload_bytes: MAX_RPC,
            // Vec<u8> commands visit one value per byte. Bound both bytes and
            // aggregate visits so declared hostile lengths cannot allocate freely.
            max_values: MAX_RPC + 16_384,
            max_depth: 12,
        },
    )
    .map_err(invalid)?;
    if wire.group != group {
        return Err(NetworkDirectoryError::Forbidden);
    }
    let claimed = match &wire.rpc {
        RaftRpc::RequestVote { candidate, .. } => Some(candidate),
        RaftRpc::AppendEntries { leader, .. }
        | RaftRpc::ReadIndex { leader, .. }
        | RaftRpc::InstallSnapshot { leader, .. } => Some(leader),
        _ => None,
    };
    if claimed.is_some_and(|id| id != peer) {
        return Err(NetworkDirectoryError::Forbidden);
    }
    wire.rpc.validate_shape().map_err(invalid)?;
    Ok(wire.rpc)
}

/// A local observation, never a lease or proof of current quorum leadership.
#[derive(Debug, Clone)]
pub struct DirectoryObservation {
    pub role: Role,
    pub term: u64,
    pub applied_index: u64,
    pub leader: Option<String>,
    pub closed: bool,
    pub terminal_error: Option<NetworkDirectoryError>,
}
/// Last admitted read abandoned by its caller or expired while waiting for Raft.
/// This diagnostic is local to this process and is never a leadership proof.
#[derive(Debug, Clone)]
pub struct InterruptedRead {
    pub observed_at: Instant,
    pub deadline: Instant,
    pub context: u64,
    pub read_term: u64,
    /// Zero while waiting for a current-term commit.
    pub barrier_index: u64,
    /// Distinct confirmations for this context, including the originating leader.
    pub confirmations: usize,
    pub quorum_confirmed: bool,
    pub current_term: u64,
    pub leader: Option<String>,
    pub applied_index: u64,
}
impl Default for DirectoryObservation {
    fn default() -> Self {
        Self {
            role: Role::Follower,
            term: 0,
            applied_index: 0,
            leader: None,
            closed: false,
            terminal_error: None,
        }
    }
}
enum Request {
    Membership(Bytes, Instant, oneshot::Sender<Result<MembershipStatus>>),
    Read(
        DirQuery,
        Option<FrameSender>,
        Instant,
        OwnedSemaphorePermit,
        oneshot::Sender<Result<super::DirectoryRead>>,
    ),
    Client(
        String,
        Bytes,
        oneshot::Sender<Result<super::DirectoryRequestStatus>>,
    ),
    Ownership(
        String,
        Bytes,
        Instant,
        oneshot::Sender<Result<super::ownership::OwnershipStatus>>,
    ),
    Propose(Vec<u8>, oneshot::Sender<Result<DurableDirectoryProposal>>),
    Receive(String, Bytes, oneshot::Sender<Result<()>>),
    Query(DirQuery, oneshot::Sender<Result<Option<DirEntry>>>),
    Status(
        DurableDirectoryProposal,
        oneshot::Sender<Result<DurableDirectoryStatus>>,
    ),
    Compact(oneshot::Sender<Result<u64>>),
}
struct Command {
    request: Request,
    _budget: OwnedSemaphorePermit,
}
struct PendingRead {
    ticket: crate::raft::ReadTicket,
    deadline: Instant,
    reply: ReadReply,
    _slot: OwnedSemaphorePermit,
    _budget: OwnedSemaphorePermit,
}

enum ShardOperation {
    Write(u64),
    Control,
    Replace,
}
enum ReadReply {
    Membership {
        expected: MembershipVersion,
        next: Option<Vec<String>>,
        reply: oneshot::Sender<Result<MembershipStatus>>,
    },
    ShardRequest {
        client: String,
        operation: ShardOperation,
        id: String,
        command: super::ownership::OwnershipCommand,
        reply: oneshot::Sender<Result<super::ownership::OwnershipStatus>>,
    },
    Directory(
        DirQuery,
        Option<FrameSender>,
        oneshot::Sender<Result<super::DirectoryRead>>,
    ),
    Ownership(
        String,
        super::ownership::View,
        oneshot::Sender<Result<super::ownership::OwnershipStatus>>,
    ),
}
impl ReadReply {
    fn closed(&self) -> bool {
        match self {
            Self::Membership { reply, .. } => reply.is_closed(),
            Self::Directory(_, _, reply) => reply.is_closed(),
            Self::Ownership(_, _, reply) => reply.is_closed(),
            Self::ShardRequest { reply, .. } => reply.is_closed(),
        }
    }
    fn finish(
        self,
        owner: &mut DurableDirectory,
        watches: &mut Subscriptions,
        result: Result<(u64, u64)>,
    ) {
        match self {
            Self::Membership {
                expected,
                next,
                reply,
            } => {
                let _ = reply.send(result.and_then(|_| {
                    let view = owner.membership_status().map_err(durable_error)?;
                    if view.version != expected {
                        return Err(invalid("membership observation is stale"));
                    }
                    match next {
                        Some(voters) => owner.begin_membership_change(voters),
                        None => owner.finish_membership_change(),
                    }
                    .map_err(durable_error)?;
                    owner.membership_status().map_err(durable_error)
                }));
            }
            Self::ShardRequest {
                client,
                operation,
                id,
                command,
                reply,
            } => {
                let _ = reply.send(result.and_then(|_| {
                    match operation {
                        ShardOperation::Write(window) => {
                            owner.write_in_window(&client, window, &id, &command)
                        }
                        ShardOperation::Control => {
                            owner.submit_shard_control(&client, &id, &command)
                        }
                        ShardOperation::Replace => {
                            owner.submit_shard_transition(&client, &id, &command, true)
                        }
                    }
                    .map_err(durable_error)
                }));
            }
            Self::Directory(query, subscriber, reply) => {
                let _ = reply.send(result.and_then(|(barrier, term)| {
                    let read = owner.directory_view(&query, barrier, term);
                    if let (DirQuery::Resolve { prefix_or_node }, Some(peer), Some(entry)) =
                        (query, subscriber, &read.entry)
                    {
                        watches.register(prefix_or_node, peer, entry.version, entry.ttl_s)?;
                    }
                    Ok(read)
                }));
            }
            Self::Ownership(resource, view, reply) => {
                let _ =
                    reply.send(result.map(|(_, term)| owner.ownership_view(&resource, view, term)));
            }
        }
    }
}

struct Reads {
    slots: Arc<Semaphore>,
    pending: Vec<PendingRead>,
    watches: Subscriptions,
}
impl Reads {
    fn begin(
        &mut self,
        owner: &mut DurableDirectory,
        reply: ReadReply,
        deadline: Instant,
        slot: OwnedSemaphorePermit,
        budget: OwnedSemaphorePermit,
    ) {
        if reply.closed() {
            return;
        }
        if Instant::now() >= deadline {
            reply.finish(
                owner,
                &mut self.watches,
                Err(NetworkDirectoryError::Timeout),
            );
            return;
        }
        match owner.begin_quorum_read().map_err(durable_error) {
            Ok(ticket) => self.pending.push(PendingRead {
                ticket,
                deadline,
                reply,
                _slot: slot,
                _budget: budget,
            }),
            Err(error) => reply.finish(owner, &mut self.watches, Err(error)),
        }
    }
}

/// Clones do not own the disk thread or network lifetime. Drop/close of the
/// NetworkDirectory fences all handles. Cancelling a submitted write may leave
/// it committed; use its receipt if available, not a blind non-idempotent retry.
#[derive(Clone)]
pub struct DirectoryHandle {
    interrupted_read: watch::Receiver<Option<InterruptedRead>>,
    group: Arc<str>,
    reads: Arc<Semaphore>,
    tx: sync::SyncSender<Command>,
    budget: Arc<Semaphore>,
    stop: CancellationToken,
    observation: watch::Receiver<DirectoryObservation>,
    peers: Arc<Vec<String>>,
    // A still-connected issuer can lose quorum and miss a committed migration.
    // Bound a subscribed wire mapping's fresh interval to one election base,
    // rounded up to the wire TTL's whole-second resolution.
    replica_cache_ttl_s: Option<u32>,
    pid: u32,
}
impl DirectoryHandle {
    pub(crate) async fn membership_request(&self, bytes: Bytes) -> Result<MembershipStatus> {
        if bytes.len() > 32 * 1024 {
            return Err(NetworkDirectoryError::Capacity);
        }
        let size = bytes.len();
        let (tx, rx) = oneshot::channel();
        self.submit(Request::Membership(bytes, Instant::now(), tx), size)?;
        self.response(rx).await
    }
    /// Schedule a durable application checkpoint on the group's disk owner.
    pub async fn compact(&self) -> Result<u64> {
        let (tx, rx) = oneshot::channel();
        self.submit(Request::Compact(tx), 1)?;
        self.response(rx).await
    }
    /// Admitted linear reads, including queued commands and pending quorum waits.
    /// Released after completion, cancellation cleanup or owner shutdown.
    pub fn pending_linear_reads(&self) -> usize {
        READ_SLOTS - self.reads.available_permits()
    }
    /// A client transport timeout can precede admission or this worker's sample.
    pub fn last_interrupted_read(&self) -> Option<InterruptedRead> {
        self.interrupted_read.borrow().clone()
    }
    pub(crate) fn group(&self) -> &str {
        &self.group
    }
    /// A fresh ReadIndex confirmation per invocation. The deadline covers
    /// admission and quorum wait; term initialization may append one barrier.
    pub async fn query_linearizable(
        &self,
        query: &DirQuery,
        timeout: Duration,
    ) -> Result<super::DirectoryRead> {
        self.query_with_subscriber(query, timeout, None).await
    }

    pub(crate) async fn resolve_subscribed(
        &self,
        key: &str,
        peer: &FrameSender,
    ) -> std::result::Result<Option<DirEntry>, String> {
        self.query_with_subscriber(
            &DirQuery::Resolve {
                prefix_or_node: key.to_owned(),
            },
            Duration::from_secs(2),
            Some(peer.clone()),
        )
        .await
        .map(|read| {
            let mut entry = read.entry?;
            if let Some(limit) = self.replica_cache_ttl_s {
                entry.ttl_s = entry.ttl_s.min(limit);
            }
            Some(entry)
        })
        .map_err(|e| e.to_string())
    }

    async fn query_with_subscriber(
        &self,
        query: &DirQuery,
        timeout: Duration,
        peer: Option<FrameSender>,
    ) -> Result<super::DirectoryRead> {
        self.check()?;
        let size = super::validate_query(query).map_err(invalid)?;
        if timeout.is_zero() || timeout > Duration::from_secs(60) {
            return Err(invalid("read timeout must be in (0,60s]"));
        }
        let slot = self
            .reads
            .clone()
            .try_acquire_owned()
            .map_err(|_| NetworkDirectoryError::Capacity)?;
        let (tx, rx) = oneshot::channel();
        self.submit(
            Request::Read(query.clone(), peer, Instant::now() + timeout, slot, tx),
            size,
        )?;
        tokio::time::timeout(timeout, self.response(rx))
            .await
            .map_err(|_| NetworkDirectoryError::Timeout)?
    }
    pub(crate) async fn client_request(
        &self,
        client: &str,
        payload: Bytes,
    ) -> Result<super::DirectoryRequestStatus> {
        self.check()?;
        let size = payload.len() + client.len();
        let (tx, rx) = oneshot::channel();
        self.submit(Request::Client(client.into(), payload, tx), size)?;
        self.response(rx).await
    }
    pub(crate) async fn ownership_request(
        &self,
        client: &str,
        payload: Bytes,
    ) -> Result<super::ownership::OwnershipStatus> {
        self.check()?;
        let size = payload.len() + client.len();
        let (tx, rx) = oneshot::channel();
        self.submit(
            Request::Ownership(client.into(), payload, Instant::now(), tx),
            size,
        )?;
        self.response(rx).await
    }
    fn check(&self) -> Result<()> {
        if self.pid != std::process::id() || self.stop.is_cancelled() {
            Err(NetworkDirectoryError::Closed)
        } else {
            Ok(())
        }
    }
    fn submit(&self, request: Request, bytes: usize) -> Result<()> {
        self.check()?;
        let budget = self
            .budget
            .clone()
            .try_acquire_many_owned(
                u32::try_from(bytes.max(1)).map_err(|_| NetworkDirectoryError::Capacity)?,
            )
            .map_err(|_| NetworkDirectoryError::Capacity)?;
        self.tx
            .try_send(Command {
                request,
                _budget: budget,
            })
            .map_err(|e| match e {
                sync::TrySendError::Full(_) => NetworkDirectoryError::Capacity,
                sync::TrySendError::Disconnected(_) => NetworkDirectoryError::Closed,
            })
    }
    async fn response<T>(&self, rx: oneshot::Receiver<Result<T>>) -> Result<T> {
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => Err(NetworkDirectoryError::Closed),
            result = rx => result.map_err(|_| NetworkDirectoryError::Closed)?,
        }
    }
    /// Wait for the disk worker's terminal state, including its failure reason.
    pub async fn wait_closed(&self) -> DirectoryObservation {
        if self.pid != std::process::id() {
            return self.observation();
        }
        let mut status = self.observation.clone();
        while !status.borrow_and_update().closed {
            if status.changed().await.is_err() {
                break;
            }
        }
        self.observation()
    }
    pub fn observation(&self) -> DirectoryObservation {
        let mut view = self.observation.borrow().clone();
        if self.check().is_err() {
            view.closed = true;
            view.role = Role::Follower;
            view.leader = None;
        }
        view
    }
    pub async fn propose(&self, cmd: &DirCmd) -> Result<DurableDirectoryProposal> {
        self.check()?;
        let bytes = cmd.encode().map_err(invalid)?;
        let size = bytes.len();
        let (tx, rx) = oneshot::channel();
        self.submit(Request::Propose(bytes, tx), size)?;
        self.response(rx).await
    }
    pub async fn proposal_status(
        &self,
        receipt: &DurableDirectoryProposal,
    ) -> Result<DurableDirectoryStatus> {
        let (tx, rx) = oneshot::channel();
        self.submit(Request::Status(receipt.clone(), tx), 1)?;
        self.response(rx).await
    }
    /// Read only the locally applied state. A partitioned former leader may be stale.
    pub async fn query_local(&self, query: &DirQuery) -> Result<Option<DirEntry>> {
        let text = match query {
            DirQuery::Resolve { prefix_or_node } => prefix_or_node,
            DirQuery::BorderFor { prefix } => prefix,
            DirQuery::NodesForKey { key } => key,
        };
        if text.len() > 4096 {
            return Err(NetworkDirectoryError::Capacity);
        }
        let (tx, rx) = oneshot::channel();
        self.submit(Request::Query(query.clone(), tx), text.len())?;
        self.response(rx).await
    }
    // Only ingress may call this with its authenticated transport identity.
    pub(crate) async fn receive(&self, peer: &str, bytes: Bytes) -> Result<()> {
        self.check()?;
        if !self.peers.iter().any(|p| p == peer) {
            return Err(NetworkDirectoryError::Forbidden);
        }
        if bytes.len() > MAX_RPC {
            return Err(NetworkDirectoryError::Capacity);
        }
        let (tx, rx) = oneshot::channel();
        let size = bytes.len();
        self.submit(Request::Receive(peer.into(), bytes, tx), size)?;
        self.response(rx).await
    }
}

struct Lookup {
    handle: DirectoryHandle,
    fallback: Arc<dyn LocalLookup>,
}
#[async_trait::async_trait]
impl LocalLookup for Lookup {
    async fn lookup(&self, path: &str) -> Option<Box<dyn parrot_api::address::ActorRef>> {
        self.fallback.lookup(path).await
    }
    fn directory_receiver(&self) -> Option<DirectoryHandle> {
        Some(self.handle.clone())
    }
    fn durable_receiver(&self, path: &str) -> Option<Arc<dyn crate::durable::DurableReceiver>> {
        self.fallback.durable_receiver(path)
    }
    fn forwarding_target(&self, path: &str) -> Option<String> {
        self.fallback.forwarding_target(path)
    }
}

struct PeerOutbox {
    replication: mpsc::Sender<Bytes>,
    reads: mpsc::Sender<Bytes>,
}
struct PeerInbox {
    replication: mpsc::Receiver<Bytes>,
    reads: mpsc::Receiver<Bytes>,
    prefer_reads: bool,
}
fn peer_queue() -> (PeerOutbox, PeerInbox) {
    let (replication, rx) = mpsc::channel(1);
    // A heartbeat and its ReadIndex probes are emitted in one disk turn.
    // Reserve space for the small control frames without buffering more log data.
    let (reads, read_rx) = mpsc::channel(READ_SLOTS);
    (
        PeerOutbox { replication, reads },
        PeerInbox {
            replication: rx,
            reads: read_rx,
            prefer_reads: false,
        },
    )
}
impl PeerOutbox {
    fn enqueue(&self, group: &str, rpc: RaftRpc) -> Result<()> {
        let queue = match rpc {
            RaftRpc::ReadIndex { .. } | RaftRpc::ReadIndexResp { .. } => &self.reads,
            _ => &self.replication,
        };
        let payload = bincode::serde::encode_to_vec(
            WireRpc {
                group: group.to_owned(),
                rpc,
            },
            bincode::config::standard(),
        )
        .map_err(operation)?;
        if payload.len() > MAX_RPC {
            return Err(operation("outbound Raft RPC exceeds wire budget"));
        }
        // The Raft election/heartbeat retries a full queue; never block the owner.
        let _ = queue.try_send(Bytes::from(payload));
        Ok(())
    }
}
impl PeerInbox {
    async fn recv(&mut self) -> Option<Bytes> {
        let (first, second) = if self.prefer_reads {
            (&mut self.reads, &mut self.replication)
        } else {
            (&mut self.replication, &mut self.reads)
        };
        tokio::select! {
            biased;
            message = first.recv() => match message {
                Some(payload) => {
                    self.prefer_reads = !self.prefer_reads;
                    Some(payload)
                }
                None => second.recv().await,
            },
            message = second.recv() => match message {
                Some(payload) => Some(payload),
                None => first.recv().await,
            },
        }
    }
}
type PendingPeer = (Vec<NodeAddr>, PeerInbox);

/// Owns a single Directory group and its RemoteActorSystem. Alternate
/// addresses identify the same replica. Standard parrot-node
/// installs this owner when its Directory role and persistent group are configured.
pub struct NetworkDirectory {
    handle: DirectoryHandle,
    worker: Option<std::thread::JoinHandle<()>>,
    remote: Option<Arc<RemoteActorSystem>>,
    tasks: TaskTracker,
    pending: Option<Vec<PendingPeer>>,
    attempt_timeout: Duration,
}
impl NetworkDirectory {
    pub async fn start(
        directory: impl Into<PathBuf>,
        group: impl Into<String>,
        config: RemoteConfig,
        peers: Vec<NodeAddr>,
        fallback: Arc<dyn LocalLookup>,
    ) -> Result<Self> {
        Self::start_with_timing(
            directory,
            group,
            config,
            peers,
            fallback,
            DirectoryTiming::default(),
        )
        .await
    }
    pub async fn start_with_timing(
        directory: impl Into<PathBuf>,
        group: impl Into<String>,
        config: RemoteConfig,
        peers: Vec<NodeAddr>,
        fallback: Arc<dyn LocalLookup>,
        timing: DirectoryTiming,
    ) -> Result<Self> {
        let mut owner =
            Self::prepare_with_timing(directory, group, config, peers, fallback, timing).await?;
        owner.start_transport().await?;
        Ok(owner)
    }
    /// Open and validate storage without accepting or dialing network traffic.
    /// This allows an application to finish actor/gateway assembly before start.
    pub async fn prepare_with_timing(
        directory: impl Into<PathBuf>,
        group: impl Into<String>,
        config: RemoteConfig,
        peers: Vec<NodeAddr>,
        fallback: Arc<dyn LocalLookup>,
        timing: DirectoryTiming,
    ) -> Result<Self> {
        Self::prepare_with_automatic_snapshots(
            directory, group, config, peers, fallback, timing, true,
        )
        .await
    }
    pub async fn prepare_with_automatic_snapshots(
        directory: impl Into<PathBuf>,
        group: impl Into<String>,
        config: RemoteConfig,
        peers: Vec<NodeAddr>,
        fallback: Arc<dyn LocalLookup>,
        timing: DirectoryTiming,
        automatic_snapshots: bool,
    ) -> Result<Self> {
        Self::prepare_configured(
            directory,
            group,
            config,
            peers,
            fallback,
            timing,
            DirectoryStorageOptions {
                automatic_snapshots,
                initial_voters: None,
            },
        )
        .await
    }
    pub async fn prepare_configured(
        directory: impl Into<PathBuf>,
        group: impl Into<String>,
        config: RemoteConfig,
        peers: Vec<NodeAddr>,
        fallback: Arc<dyn LocalLookup>,
        timing: DirectoryTiming,
        options: DirectoryStorageOptions,
    ) -> Result<Self> {
        Self::prepare_with_snapshot_format(
            directory,
            group,
            config,
            peers,
            fallback,
            timing,
            DirectoryReplicaOptions {
                initial_voters: options.initial_voters,
                automatic_snapshots: options.automatic_snapshots,
                compressed_snapshots: false,
            },
        )
        .await
    }
    /// Select v3 writing only after all participants support compressed node blocks.
    pub async fn prepare_with_snapshot_format(
        directory: impl Into<PathBuf>,
        group: impl Into<String>,
        config: RemoteConfig,
        peers: Vec<NodeAddr>,
        fallback: Arc<dyn LocalLookup>,
        timing: DirectoryTiming,
        options: DirectoryReplicaOptions,
    ) -> Result<Self> {
        timing.validate().map_err(invalid)?;
        tokio::runtime::Handle::try_current().map_err(invalid)?;
        let directory = directory.into();
        let group = group.into();
        if group.is_empty() || group.len() > 1011 || group.chars().any(char::is_control) {
            return Err(invalid("invalid group identifier"));
        }
        if !(matches!(config.security, RemoteSecurity::MutualTls { .. })
            || (config.scheme == "mem" && matches!(config.security, RemoteSecurity::Local)))
        {
            return Err(invalid(
                "Directory requires mTLS, or process-local memory security",
            ));
        }
        let mut routes: HashMap<String, Vec<NodeAddr>> = HashMap::new();
        if peers.len() > 64 {
            return Err(NetworkDirectoryError::Capacity);
        }
        for peer in peers {
            parrot_config::endpoint::validate_node_id(&peer.node_id).map_err(invalid)?;
            if peer.node_id.len() > 1024
                || !peer.identity_is_explicit
                || peer.scheme != config.scheme
                || peer.node_id == config.node_id
            {
                return Err(invalid("invalid or self peer route"));
            }
            let candidates = routes.entry(peer.node_id.clone()).or_default();
            if candidates.contains(&peer) {
                return Err(invalid("duplicate peer route"));
            }
            candidates.push(peer);
        }
        if routes.len() > MAX_PEERS {
            return Err(NetworkDirectoryError::Capacity);
        }
        let members: Vec<_> = routes.keys().cloned().collect();
        let id = config.node_id.clone();
        let (tx, rx) = sync::sync_channel(64);
        let (status, observation) = watch::channel(DirectoryObservation::default());
        let stop = CancellationToken::new();
        let (interruptions, interrupted_read) = watch::channel(None);
        let handle = DirectoryHandle {
            interrupted_read,
            group: Arc::from(group.as_str()),
            reads: Arc::new(Semaphore::new(READ_SLOTS)),
            tx,
            budget: Arc::new(Semaphore::new(COMMAND_BYTES)),
            stop: stop.clone(),
            observation,
            peers: Arc::new(members.clone()),
            replica_cache_ttl_s: (!members.is_empty())
                .then_some(timing.election_ms.div_ceil(1000) as u32),
            pid: std::process::id(),
        };
        let mut outputs = HashMap::new();
        let mut inputs = Vec::new();
        for (id, candidates) in routes {
            let (tx, rx) = peer_queue();
            outputs.insert(id, tx);
            inputs.push((candidates, rx));
        }
        let (ready, opened) = oneshot::channel();
        let read_slots = handle.reads.clone();
        let worker = std::thread::Builder::new()
            .name("parrot-directory".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut roster = members;
                    if options.initial_voters.is_some() {
                        roster.push(id.clone());
                    }
                    let mut owner = DurableDirectory::open_configured(
                        directory,
                        &group,
                        id,
                        roster,
                        Arc::new(RealClock {
                            election_ms: timing.election_ms,
                            heartbeat_ms: timing.heartbeat_ms,
                        }),
                        options,
                    )
                    .map_err(operation)?;
                    let replication_group = owner.replication_group(&group);
                    publish(&owner, &status);
                    let _ = ready.send(replication_group.clone());
                    let mut tick = Instant::now();
                    let mut reads = Reads {
                        slots: read_slots,
                        pending: Vec::new(),
                        watches: Subscriptions::default(),
                    };
                    while !stop.is_cancelled() {
                        if tick.elapsed() >= TICK {
                            owner.tick().map_err(operation)?;
                            tick = Instant::now();
                        }
                        match rx.recv_timeout(TICK.saturating_sub(tick.elapsed())) {
                            Ok(command) if !stop.is_cancelled() => {
                                apply(&mut owner, &group, &replication_group, command, &mut reads)
                            }
                            Ok(_) => break,
                            Err(sync::RecvTimeoutError::Timeout) => {}
                            Err(sync::RecvTimeoutError::Disconnected) => break,
                        }
                        if owner.is_closed() {
                            return Err(operation(
                                owner.failure_reason().unwrap_or("durable owner closed"),
                            ));
                        }
                        reads
                            .watches
                            .publish(owner.resident_state().map_err(operation)?);
                        finish_reads(
                            &mut owner,
                            &mut reads.pending,
                            &mut reads.watches,
                            &interruptions,
                        );
                        publish(&owner, &status);
                        for (peer, rpc) in owner.outbox().map_err(operation)? {
                            if let Some(output) = outputs.get(&peer) {
                                output.enqueue(&replication_group, rpc)?;
                            }
                        }
                    }
                    Ok(())
                }))
                .unwrap_or_else(|_| Err(operation("Directory worker panicked")));
                stop.cancel();
                status.send_modify(|view| {
                    view.closed = true;
                    view.role = Role::Follower;
                    view.leader = None;
                    view.terminal_error = result.err();
                });
            })
            .map_err(operation)?;
        // Construct the cancellation guard before awaiting readiness. Cancelling
        // startup, a bind failure or any later error must release the file lock.
        let mut host = Self {
            handle,
            worker: Some(worker),
            remote: None,
            tasks: TaskTracker::new(),
            pending: Some(inputs),
            attempt_timeout: Duration::from_millis(timing.rpc_timeout_ms),
        };
        let Ok(replication_group) = opened.await else {
            host.wait_worker().await;
            return Err(host
                .handle
                .observation()
                .terminal_error
                .unwrap_or(NetworkDirectoryError::Closed));
        };
        let remote = RemoteActorSystem::new(
            config,
            Arc::new(Lookup {
                handle: host.handle.clone(),
                fallback,
            }),
        )
        .map_err(operation)?;
        remote.set_directory_replicas(&replication_group, &host.handle.peers);
        remote
            .ingress
            .wire_directory
            .set(host.handle.clone())
            .map_err(|_| operation("Directory resolver already installed"))?;
        host.remote = Some(remote);
        Ok(host)
    }
    /// Start network admission and peer pumps after local application assembly.
    /// Repeated calls are harmless; a closed owner cannot be restarted.
    pub async fn start_transport(&mut self) -> Result<()> {
        self.handle.check()?;
        let remote = self.remote().clone();
        remote.start().await.map_err(operation)?;
        let Some(inputs) = self.pending.take() else {
            return Ok(());
        };
        for (peers, rx) in inputs {
            self.tasks.spawn(pump(
                Arc::downgrade(&remote),
                self.handle.stop.clone(),
                peers,
                rx,
                self.attempt_timeout,
            ));
        }
        let stop = self.handle.stop.clone();
        let mut shutdown = remote.shutdown_signal();
        self.tasks.spawn(async move {
            tokio::select! {
                _ = stop.cancelled() => {},
                _ = shutdown.wait_for(|closed| *closed) => { stop.cancel(); },
            }
        });
        Ok(())
    }
    pub fn handle(&self) -> DirectoryHandle {
        self.handle.clone()
    }
    pub fn remote(&self) -> &Arc<RemoteActorSystem> {
        self.remote.as_ref().expect("started Directory")
    }
    pub async fn close(&mut self) -> Result<()> {
        if self.handle.pid != std::process::id() {
            return Err(NetworkDirectoryError::Closed);
        }
        self.handle.stop.cancel();
        self.tasks.close();
        if let Some(remote) = &self.remote {
            remote.shutdown().await.map_err(operation)?;
        }
        self.tasks.wait().await;
        self.wait_worker().await;
        self.handle.observation().terminal_error.map_or(Ok(()), Err)
    }
    async fn wait_worker(&mut self) {
        let mut status = self.handle.observation.clone();
        while !status.borrow_and_update().closed {
            if status.changed().await.is_err() {
                break;
            }
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
impl Drop for NetworkDirectory {
    fn drop(&mut self) {
        if self.handle.pid == std::process::id() {
            self.handle.stop.cancel();
            self.tasks.close();
            if let Some(remote) = &self.remote {
                remote.begin_close();
            }
            // This can wait for an already-started fsync; it never needs Tokio
            // scheduling. Use close().await for the network completion barrier.
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }
}
fn publish(owner: &DurableDirectory, status: &watch::Sender<DirectoryObservation>) {
    status.send_replace(DirectoryObservation {
        role: owner.role(),
        term: owner.current_term(),
        applied_index: owner.applied_index(),
        leader: owner.leader_hint().map(str::to_owned),
        closed: false,
        terminal_error: None,
    });
}
fn apply(
    owner: &mut DurableDirectory,
    group: &str,
    replication_group: &str,
    command: Command,
    reads: &mut Reads,
) {
    match command.request {
        Request::Membership(bytes, received, reply) => {
            if reply.is_closed() {
                return;
            }
            let request = super::membership::decode(&bytes, group).and_then(|(op, timeout)| {
                let view = owner.membership_status().map_err(durable_error)?;
                let (expected, next) = match op {
                    MembershipOperation::Observe => return Ok((view, None)),
                    MembershipOperation::Begin { expected, voters } => (expected, Some(voters)),
                    MembershipOperation::Finish { expected } => (expected, None),
                };
                if view.configuration.is_none() {
                    return Err(invalid("fixed group"));
                }
                if !view.is_leader {
                    return Err(NetworkDirectoryError::NotLeader(view.leader));
                }
                if expected != view.version {
                    return Err(invalid("membership observation is stale"));
                }
                let slot = reads
                    .slots
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| NetworkDirectoryError::Capacity)?;
                Ok((view, Some((expected, next, received + timeout, slot))))
            });
            match request {
                Ok((_, Some((expected, next, deadline, slot)))) => reads.begin(
                    owner,
                    ReadReply::Membership {
                        expected,
                        next,
                        reply,
                    },
                    deadline,
                    slot,
                    command._budget,
                ),
                Ok((view, None)) => {
                    let _ = reply.send(Ok(view));
                }
                Err(e) => {
                    let _ = reply.send(Err(e));
                }
            }
        }
        Request::Read(query, peer, deadline, slot, reply) => {
            reads.begin(
                owner,
                ReadReply::Directory(query, peer, reply),
                deadline,
                slot,
                command._budget,
            );
        }
        Request::Client(client, bytes, reply) => {
            if !reply.is_closed() {
                let result = super::client::decode(&bytes).and_then(|request| {
                    if request.group != group {
                        return Err(NetworkDirectoryError::Forbidden);
                    }
                    match request.operation {
                        super::client::Operation::RetireThrough { through } => owner
                            .retire_requests_through(&client, &through)
                            .map_err(durable_error),
                        super::client::Operation::Submit { id, command } => owner
                            .submit_request(&client, &id, &command)
                            .map_err(durable_error),
                        super::client::Operation::Status { id, digest } => owner
                            .request_status(&client, &id, digest)
                            .map_err(durable_error),
                    }
                });
                let _ = reply.send(result);
            }
        }
        Request::Ownership(client, bytes, received, reply) => {
            if !reply.is_closed() {
                use super::ownership::Operation;
                let (target, timeout_ms) = match super::ownership::wire_decode(&bytes, group) {
                    Ok(Operation::Current {
                        resource,
                        view,
                        timeout_ms,
                    }) => (ReadReply::Ownership(resource, view, reply), timeout_ms),
                    Ok(Operation::WindowWrite {
                        window,
                        id,
                        command,
                        timeout_ms,
                    }) => (
                        ReadReply::ShardRequest {
                            client,
                            operation: ShardOperation::Write(window),
                            id,
                            command,
                            reply,
                        },
                        timeout_ms,
                    ),
                    Ok(Operation::ShardControl {
                        id,
                        command,
                        timeout_ms,
                    }) => (
                        ReadReply::ShardRequest {
                            client,
                            operation: ShardOperation::Control,
                            id,
                            command,
                            reply,
                        },
                        timeout_ms,
                    ),
                    Ok(Operation::ReplaceShardHolder {
                        id,
                        resource,
                        expected,
                        timeout_ms,
                    }) => (
                        ReadReply::ShardRequest {
                            client,
                            id,
                            command: super::ownership::OwnershipCommand::Claim {
                                resource,
                                expected: Some(expected),
                            },
                            operation: ShardOperation::Replace,
                            reply,
                        },
                        timeout_ms,
                    ),
                    Ok(Operation::RetireThrough { through }) => {
                        let _ = reply.send(
                            owner
                                .retire_ownership_through(&client, &through)
                                .map_err(durable_error),
                        );
                        return;
                    }
                    Ok(Operation::RetireWriteWindows { resource, through }) => {
                        let _ = reply.send(
                            owner
                                .retire_write_windows(&client, &resource, through)
                                .map_err(durable_error),
                        );
                        return;
                    }
                    Ok(Operation::Submit { id, command }) => {
                        let _ = reply.send(
                            owner
                                .submit_ownership(&client, &id, &command)
                                .map_err(durable_error),
                        );
                        return;
                    }
                    Ok(Operation::Status { id, digest }) => {
                        let _ = reply.send(
                            owner
                                .ownership_status(&client, &id, digest)
                                .map_err(durable_error),
                        );
                        return;
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        return;
                    }
                };
                match reads.slots.clone().try_acquire_owned() {
                    Ok(slot) => reads.begin(
                        owner,
                        target,
                        received + Duration::from_millis(timeout_ms),
                        slot,
                        command._budget,
                    ),
                    Err(_) => target.finish(
                        owner,
                        &mut reads.watches,
                        Err(NetworkDirectoryError::Capacity),
                    ),
                }
            }
        }
        Request::Propose(bytes, reply) => {
            if !reply.is_closed() {
                let result = DirCmd::decode(&bytes)
                    .map_err(invalid)
                    .and_then(|cmd| owner.propose(&cmd).map_err(durable_error));
                let _ = reply.send(result);
            }
        }
        Request::Receive(peer, bytes, reply) => {
            if !reply.is_closed() {
                let result = decode(&bytes, replication_group, &peer)
                    .and_then(|rpc| owner.step(peer, rpc).map_err(durable_error));
                let _ = reply.send(result);
            }
        }
        Request::Query(query, reply) => {
            let _ = reply.send(owner.query_local(&query).map_err(operation));
        }
        Request::Status(receipt, reply) => {
            let _ = reply.send(owner.proposal_status(&receipt).map_err(operation));
        }
        Request::Compact(reply) => {
            if !reply.is_closed() {
                let _ = reply.send(owner.compact().map_err(durable_error));
            }
        }
    }
}
fn finish_reads(
    owner: &mut DurableDirectory,
    reads: &mut Vec<PendingRead>,
    watches: &mut Subscriptions,
    interruptions: &watch::Sender<Option<InterruptedRead>>,
) {
    let mut i = 0;
    while i < reads.len() {
        let pending = &mut reads[i];
        let observed_at = Instant::now();
        if pending.reply.closed() || observed_at >= pending.deadline {
            let pending = reads.swap_remove(i);
            let (barrier_index, confirmations, quorum_confirmed) = pending.ticket.progress();
            interruptions.send_replace(Some(InterruptedRead {
                observed_at,
                deadline: pending.deadline,
                context: pending.ticket.context,
                read_term: pending.ticket.term(),
                barrier_index,
                confirmations,
                quorum_confirmed,
                current_term: owner.current_term(),
                leader: owner.leader_hint().map(str::to_owned),
                applied_index: owner.applied_index(),
            }));
            if !pending.reply.closed() {
                pending
                    .reply
                    .finish(owner, watches, Err(NetworkDirectoryError::Timeout));
            }
            continue;
        }
        let result = owner
            .poll_quorum_read(&mut pending.ticket)
            .map_err(durable_error);
        match result {
            Ok(None) => i += 1,
            result => {
                let pending = reads.swap_remove(i);
                pending.reply.finish(
                    owner,
                    watches,
                    result.map(|read| (read.expect("completed read"), pending.ticket.term())),
                );
            }
        }
    }
}
async fn pump(
    remote: std::sync::Weak<RemoteActorSystem>,
    stop: CancellationToken,
    peers: Vec<NodeAddr>,
    mut rx: PeerInbox,
    attempt_timeout: Duration,
) {
    let node_id = peers[0].node_id.clone();
    let mut candidate = 0usize;
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            payload = rx.recv() => {
                let Some(payload) = payload else { break; };
                let Some(system) = remote.upgrade() else { break; };
                let attempt = async {
                    if system.sender_of(&node_id).is_none_or(|s| s.node_id() != node_id) {
                        let route = &peers[candidate];
                        candidate = (candidate + 1) % peers.len();
                        system.connect(route).await.map_err(operation)?;
                    }
                    let sender = system.sender_of(&node_id).ok_or(NetworkDirectoryError::Closed)?;
                    if sender.node_id() != node_id || !matches!(sender.authentication(), PeerAuthentication::MutualTls | PeerAuthentication::InProcess) {
                        return Err(NetworkDirectoryError::Forbidden);
                    }
                    let cid = system.callbacks.next_cid();
                    let (reply, _pending) = system.callbacks.register_on(cid, node_id.clone(), &sender).map_err(operation)?;
                    sender.send(Frame::ask(cid, &format!("parrot://{}{RAFT_PATH}", node_id), RAFT_KEY, payload, None)).await.map_err(operation)?;
                    let response = tokio::select! {
                        biased;
                        reply = reply => reply.map_err(operation)?,
                        _ = sender.closed() => return Err(NetworkDirectoryError::Closed),
                    };
                    match response {
                        ReplyPayload::Ok(bytes, key) if key == RAFT_ACK_KEY && bytes.is_empty() => Ok(()),
                        _ => Err(operation("Raft transport acceptance rejected")),
                    }
                };
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => break,
                    result = tokio::time::timeout(attempt_timeout, attempt) => {
                        if !matches!(result, Ok(Ok(()))) {
                            crate::system::diagnostic(|| tracing::debug!(peer = %node_id, ?result, "Directory Raft delivery failed; protocol will retry"));
                        }
                    },
                }
            }
        }
    }
}
