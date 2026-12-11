use super::network::DirectoryReplicaOptions;
use super::nodes::Nodes;
use super::{
    checkpoint::{self, Requests},
    history::{Domain, Floors, Retirement},
    request::{self, StoredCommand},
    DirectoryRequestStatus,
};
use super::{
    CompactNodes, DirCmd, DirEntry, DirQuery, DirectoryApplyError, DirectorySm, DirectoryState,
};
use crate::raft::{
    Clock, DurableRaft, LogIndex, LogReserve, NodeId, RaftRpc, RaftStorageError, Role, Term,
};

use sha2::{Digest, Sha256};
#[cfg(test)]
mod legacy_capacity;
#[cfg(test)]
mod shard_takeover;
#[cfg(test)]
mod window_capacity;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc, OnceLock, Weak,
    },
};

// The largest encoded retirement contains a 1024-byte client and a 128-byte
// ID. The remaining allowance covers entry headers and a new-term barrier.
const RETIREMENT_ROOM: LogReserve = LogReserve {
    bytes: 2048,
    entries: 1,
};
const MAINTENANCE_ROOM: LogReserve = LogReserve {
    bytes: 4096,
    entries: 2,
};
const ROOM_FOR_NEXT_WRITE: LogReserve = LogReserve {
    bytes: MAINTENANCE_ROOM.bytes + super::command::MAX_COMMAND_BYTES + 32,
    entries: MAINTENANCE_ROOM.entries + 1,
};

#[derive(Debug, thiserror::Error)]
pub enum DurableDirectoryError {
    #[error(transparent)]
    Storage(#[from] RaftStorageError),
    #[error(transparent)]
    Command(#[from] DirectoryApplyError),
    #[error("directory owner closed; reopen required")]
    Closed,
}

/// Local acceptance receipt; scoped to this live host, not a durable request ID.
#[derive(Debug, Clone)]
pub struct DurableDirectoryProposal {
    index: LogIndex,
    term: Term,
    digest: [u8; 32],
    identity: Arc<()>,
    decision: Arc<AtomicU8>,
}
impl DurableDirectoryProposal {
    pub fn index(&self) -> LogIndex {
        self.index
    }
    pub fn term(&self) -> Term {
        self.term
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DurableDirectoryStatus {
    Pending,
    Applied,
    Conflict,
    Foreign,
    /// A received snapshot covers this pending receipt without retaining its
    /// command identity. Use a persistent request ID when its exact fate matters.
    Compacted,
}
struct ReceiptProof {
    term: Term,
    digest: [u8; 32],
    decision: Weak<AtomicU8>,
}

/// One read invocation, bound to its owner, term, fresh quorum context and query.
/// Poll until completion; a completed ticket cannot be reused as a new read.
#[derive(Debug)]
pub struct DirectoryReadTicket {
    read: crate::raft::ReadTicket,
    query: DirQuery,
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DirectoryRead {
    pub entry: Option<DirEntry>,
    pub barrier_index: LogIndex,
    pub applied_index: LogIndex,
    pub term: Term,
}

/// A synchronous, disk-backed Directory group, with one owner for Raft and SM.
///
/// Successful drives durably save Raft state then apply only its committed prefix
/// before exposing outbound RPCs. Open reconstructs the SM from that prefix. Run
/// on an owner thread: these methods perform blocking disk IO. Authentication,
/// network delivery is not installed by this type. Linear reads require a fresh
/// begin_linear_read ticket followed by polling while driving Raft to quorum.
/// Explicit submit_request identities rebuild deduplication with business state;
/// the original propose API retains its instance-local receipt semantics.
pub struct DurableDirectory {
    raft: DurableRaft,
    sm: DirectoryState<CompactNodes>,
    state_view: OnceLock<DirectorySm>,
    applied: LogIndex,
    automatic_snapshots: bool,
    compressed_snapshots: bool,
    last_snapshot_attempt: LogIndex,
    applied_command_bytes: usize,
    failure: Option<String>,
    peers: Vec<NodeId>,
    identity: Arc<()>,
    requests: Requests,
    floors: Floors,
    ownership: super::ownership::State,
    receipts: BTreeMap<LogIndex, Vec<ReceiptProof>>,
}
impl DurableDirectory {
    const APPLICATION: crate::raft::Application = crate::raft::Application {
        validate_command: |bytes| {
            request::decode(bytes)
                .map(|_| ())
                .map_err(|e| e.to_string())
        },
        validate_replay: checkpoint::validate_replay,
        recovery_control: Some(|bytes| {
            bytes == request::READ_BARRIER || bytes.starts_with(super::history::MAGIC)
        }),
    };
    /// Offline conversion of one existing fixed replica. Stop every old voter
    /// before conversion. Supply the whole old electorate and the new roster.
    /// Returns false if the identical binding is already in use.
    pub fn migrate_fixed(
        directory: &Path,
        group: &str,
        id: String,
        voters: Vec<NodeId>,
        roster: Vec<NodeId>,
    ) -> Result<bool, DurableDirectoryError> {
        if group.is_empty() || group.len() > 1011 || group.chars().any(char::is_control) {
            return Err(DirectoryApplyError::Invalid("invalid cluster identifier".into()).into());
        }
        Ok(DurableRaft::migrate_fixed(
            directory,
            format!("directory-v1:{group}"),
            id,
            voters,
            roster,
            Self::APPLICATION,
        )?)
    }
    pub fn open(
        directory: impl AsRef<Path>,
        cluster: impl Into<String>,
        id: impl Into<String>,
        peers: Vec<NodeId>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, DurableDirectoryError> {
        Self::open_with_automatic_snapshots(directory, cluster, id, peers, clock, true)
    }
    /// Disable automatic publication during rolling upgrades from voters that
    /// cannot install application snapshots. Manual compaction remains available.
    pub fn open_with_automatic_snapshots(
        directory: impl AsRef<Path>,
        cluster: impl Into<String>,
        id: impl Into<String>,
        peers: Vec<NodeId>,
        clock: Arc<dyn Clock>,
        automatic_snapshots: bool,
    ) -> Result<Self, DurableDirectoryError> {
        Self::open_configured(
            directory,
            cluster,
            id,
            peers,
            clock,
            DirectoryReplicaOptions {
                initial_voters: None,
                automatic_snapshots,
                compressed_snapshots: false,
            },
        )
    }
    /// Open a Directory replica with an immutable replication roster and
    /// log-driven voting membership. Use the original bootstrap voters on reopen.
    pub fn open_reconfigurable(
        directory: impl AsRef<Path>,
        cluster: impl Into<String>,
        id: impl Into<String>,
        voters: Vec<NodeId>,
        roster: Vec<NodeId>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, DurableDirectoryError> {
        Self::open_configured(
            directory,
            cluster,
            id,
            roster,
            clock,
            DirectoryReplicaOptions {
                initial_voters: Some(voters),
                automatic_snapshots: true,
                compressed_snapshots: false,
            },
        )
    }
    pub(super) fn open_configured(
        directory: impl AsRef<Path>,
        cluster: impl Into<String>,
        id: impl Into<String>,
        peers: Vec<NodeId>,
        clock: Arc<dyn Clock>,
        options: DirectoryReplicaOptions,
    ) -> Result<Self, DurableDirectoryError> {
        let cluster = cluster.into();
        if cluster.is_empty() || cluster.chars().any(char::is_control) {
            return Err(DirectoryApplyError::Invalid("invalid cluster identifier".into()).into());
        }
        let id = id.into();
        let mut members = peers.clone();
        members.retain(|p| p != &id);
        members.sort();
        members.dedup();
        // Bind the stored application schema separately from a bare Raft group.
        // The mapping is injective; no automatic adoption of a generic snapshot.
        let raft = DurableRaft::open_validated(
            directory,
            format!("directory-v1:{cluster}"),
            id,
            peers,
            options.initial_voters,
            clock,
            Self::APPLICATION,
        )?;
        let mut this = Self {
            raft,
            sm: DirectoryState::default(),
            state_view: OnceLock::new(),
            applied: 0,
            automatic_snapshots: options.automatic_snapshots,
            compressed_snapshots: options.compressed_snapshots,
            last_snapshot_attempt: 0,
            applied_command_bytes: 0,
            failure: None,
            peers: members,
            identity: Arc::new(()),
            requests: HashMap::new(),
            floors: Floors::default(),
            ownership: Default::default(),
            receipts: BTreeMap::new(),
        };
        this.apply_pending()?;
        Ok(this)
    }
    pub(super) fn replication_group(&self, group: &str) -> String {
        // No configured group can contain NUL. Fixed replicas retain the
        // original wire identity while opt-in replicas bind their bootstrap.
        self.raft.bootstrap_binding().map_or_else(
            || group.to_owned(),
            |binding| format!("\0{}:{group}", hex::encode(binding)),
        )
    }
    pub(super) fn membership_status(
        &self,
    ) -> Result<super::membership::MembershipStatus, DurableDirectoryError> {
        Ok(super::membership::MembershipStatus {
            version: super::membership::MembershipVersion {
                term: self.current_term(),
                index: self.raft.configuration_position(),
            },
            configuration: self.voter_configuration()?.cloned(),
            leader: self.leader_hint().map(str::to_owned),
            is_leader: self.role() == Role::Leader,
            applied_index: self.applied_index(),
        })
    }
    pub fn voter_configuration(
        &self,
    ) -> Result<Option<&crate::raft::VoterConfiguration>, DurableDirectoryError> {
        self.check()?;
        Ok(self.raft.voter_configuration()?)
    }
    pub fn begin_membership_change(
        &mut self,
        next: Vec<NodeId>,
    ) -> Result<LogIndex, DurableDirectoryError> {
        self.change_membership(Some(next))
    }
    pub fn finish_membership_change(&mut self) -> Result<LogIndex, DurableDirectoryError> {
        self.change_membership(None)
    }
    fn change_membership(
        &mut self,
        next: Option<Vec<NodeId>>,
    ) -> Result<LogIndex, DurableDirectoryError> {
        self.check()?;
        let index = self.raft.change_membership(next, MAINTENANCE_ROOM)?;
        self.apply_pending()?;
        Ok(index)
    }
    pub fn tick(&mut self) -> Result<(), DurableDirectoryError> {
        self.check()?;
        self.raft.tick()?;
        self.apply_pending()
    }
    /// `from` must already be bound to an authenticated transport identity.
    /// Invalid commands reject the complete RPC before any state is persisted.
    pub fn step(&mut self, from: NodeId, rpc: RaftRpc) -> Result<(), DurableDirectoryError> {
        self.check()?;
        if !self.peers.contains(&from) {
            return Ok(());
        }
        if let RaftRpc::AppendEntries { entries, .. } = &rpc {
            if entries.len() > 65_536
                || entries
                    .iter()
                    .try_fold(0usize, |n, e| n.checked_add(e.cmd.len()))
                    .is_none_or(|n| n > 16 * 1024 * 1024)
            {
                return Err(DirectoryApplyError::Capacity.into());
            }
            for e in entries {
                if let Some(bytes) = self.raft.application_bytes(&e.cmd) {
                    request::decode(bytes)?;
                }
            }
        }
        self.raft.step_validated(from, rpc, |snapshot| {
            checkpoint::decode(snapshot)
                .map(|_| ())
                .map_err(|error| error.to_string())
        })?;
        self.apply_pending()
    }
    pub fn propose(
        &mut self,
        cmd: &DirCmd,
    ) -> Result<DurableDirectoryProposal, DurableDirectoryError> {
        self.check()?;
        let bytes = cmd.encode()?;
        let digest = Sha256::digest(&bytes).into();
        let index = self.raft.propose_with_reserve(bytes, MAINTENANCE_ROOM)?;
        self.apply_pending()?;
        let decision = Arc::new(AtomicU8::new(u8::from(index <= self.applied)));
        if index > self.applied {
            self.receipts.entry(index).or_default().push(ReceiptProof {
                term: self.raft.current_term(),
                digest,
                decision: Arc::downgrade(&decision),
            });
        }
        Ok(DurableDirectoryProposal {
            index,
            term: self.raft.current_term(),
            digest,
            identity: self.identity.clone(),
            decision,
        })
    }
    /// Enable block-compressed node snapshots after upgrading every voter and learner.
    /// All current replicas can read either format. Set this on every open to
    /// select the format for future automatic and explicit publications.
    pub fn set_compressed_snapshots(&mut self, enabled: bool) {
        self.compressed_snapshots = enabled;
    }
    /// Explicit maintenance: replace the applied log prefix with one durable
    /// checkpoint containing business state and all persistent request results.
    /// Request history remains bounded by the group's 16 MiB state budget.
    pub fn compact(&mut self) -> Result<LogIndex, DurableDirectoryError> {
        self.check()?;
        if self.applied == self.raft.snapshot_index() {
            return Ok(self.applied);
        }
        let slot = (self.applied - self.raft.snapshot_index() - 1) as usize;
        let term = self.raft.log()[slot].term;
        self.ownership.prune(&self.floors);
        let encode = if self.compressed_snapshots {
            checkpoint::encode_compressed
        } else {
            checkpoint::encode
        };
        let bytes = encode(
            self.applied,
            term,
            &self.sm,
            &self.requests,
            &self.ownership,
            &self.floors,
        )?;
        self.raft
            .compact_with_reserve(self.applied, bytes, MAINTENANCE_ROOM)?;
        self.applied_command_bytes = 0;
        self.last_snapshot_attempt = self.applied;
        Ok(self.applied)
    }
    pub fn snapshot_index(&self) -> LogIndex {
        self.raft.snapshot_index()
    }

    /// Permanently retire ordinary request IDs up to and including `through` in
    /// UTF-8 byte order for this authenticated client. Pending needs a quorum.
    pub fn retire_requests_through(
        &mut self,
        client: &str,
        through: &str,
    ) -> Result<DirectoryRequestStatus, DurableDirectoryError> {
        Ok(match self.retire(Domain::Directory, client, through)? {
            Some((index, term)) => DirectoryRequestStatus::Pending { index, term },
            None => DirectoryRequestStatus::Retired,
        })
    }

    /// Retire only the caller's ownership result history. Live fencing
    /// generations, values and other clients' results remain valid.
    pub fn retire_ownership_through(
        &mut self,
        client: &str,
        through: &str,
    ) -> Result<super::ownership::OwnershipStatus, DurableDirectoryError> {
        self.retire_ownership_domain(Domain::Ownership, client, through)
    }
    /// Advance the permanent inclusive floor for this resource and client.
    pub fn retire_write_windows(
        &mut self,
        client: &str,
        resource: &str,
        through: u64,
    ) -> Result<super::ownership::OwnershipStatus, DurableDirectoryError> {
        super::ownership::validate_resource(resource)?;
        self.retire_ownership_domain(
            Domain::ShardWrites(super::ownership::window::scope(resource)),
            client,
            &format!("{through:016x}"),
        )
    }
    fn retire_ownership_domain(
        &mut self,
        domain: Domain,
        client: &str,
        through: &str,
    ) -> Result<super::ownership::OwnershipStatus, DurableDirectoryError> {
        use super::ownership::OwnershipStatus;
        Ok(match self.retire(domain, client, through)? {
            Some((index, term)) => OwnershipStatus::Pending { index, term },
            None => OwnershipStatus::Retired,
        })
    }

    fn retire(
        &mut self,
        domain: Domain,
        client: &str,
        through: &str,
    ) -> Result<Option<(LogIndex, Term)>, DurableDirectoryError> {
        self.check()?;
        request::identity(client, through)?;
        if self.floors.retired(domain, client, through) {
            return Ok(None);
        }
        if self.role() != Role::Leader {
            return Err(RaftStorageError::NotLeader(self.leader_hint().map(str::to_owned)).into());
        }
        let term = self.current_term();
        if matches!(domain, Domain::ShardWrites(_)) {
            self.check_window_room(domain, client)?;
        }
        for (entry, cmd) in self.pending_commands() {
            if entry.term == term {
                if let Some(bytes) = cmd.strip_prefix(super::history::MAGIC) {
                    let pending = Retirement::decode(bytes)?;
                    if pending.domain == domain
                        && pending.client == client
                        && pending.through.as_str() >= through
                    {
                        return Ok(Some((entry.index, term)));
                    }
                }
            }
        }
        let bytes = Retirement {
            domain,
            client: client.into(),
            through: through.into(),
        }
        .encode()?;
        // An old leader may have supplied a full suffix before this voter was
        // elected. Reclaim an applied prefix if the local policy permits it.
        if self.automatic_snapshots && !self.raft.has_room(RETIREMENT_ROOM) {
            self.try_automatic_compaction()?;
        }
        let index = self.raft.propose(bytes)?;
        self.apply_pending()?;
        Ok((!self.floors.retired(domain, client, through)).then_some((index, term)))
    }
    pub fn outbox(&mut self) -> Result<Vec<(NodeId, RaftRpc)>, DurableDirectoryError> {
        self.check()?;
        Ok(self.raft.outbox()?)
    }
    /// Idempotent within this fixed group and authenticated client namespace.
    /// Pending acceptance is not a majority commit. IDs are retained with the log.
    pub fn submit_request(
        &mut self,
        client: &str,
        id: &str,
        command: &DirCmd,
    ) -> Result<DirectoryRequestStatus, DurableDirectoryError> {
        self.check()?;
        let bytes = request::encode_request(client, id, command)?;
        let digest = super::directory_command_digest(command)?;
        let status = self.request_status(client, id, digest)?;
        match &status {
            DirectoryRequestStatus::Applied { .. }
            | DirectoryRequestStatus::Conflict
            | DirectoryRequestStatus::Retired => return Ok(status),
            DirectoryRequestStatus::Pending { term, .. } => {
                if self.role() != Role::Leader {
                    return Err(
                        RaftStorageError::NotLeader(self.leader_hint().map(str::to_owned)).into(),
                    );
                }
                if *term == self.current_term() {
                    return Ok(status);
                }
                // A new leader cannot commit old-term entries by counting their
                // replicas alone. Append the same identity in its current term;
                // application deduplicates both entries into one business change.
            }
            DirectoryRequestStatus::Unknown => {}
        }
        let index = self.raft.propose_with_reserve(bytes, MAINTENANCE_ROOM)?;
        self.apply_pending()?;
        let status = self.request_status(client, id, digest)?;
        debug_assert_ne!(
            status,
            DirectoryRequestStatus::Unknown,
            "accepted index {index}"
        );
        Ok(status)
    }
    /// A local durable observation. Applied is a positive commit proof; Unknown
    /// or Pending on a stale replica does not establish the request's global fate.
    pub fn request_status(
        &self,
        client: &str,
        id: &str,
        digest: [u8; 32],
    ) -> Result<DirectoryRequestStatus, DurableDirectoryError> {
        self.check()?;
        request::identity(client, id)?;
        if self.floors.retired(Domain::Directory, client, id) {
            return Ok(DirectoryRequestStatus::Retired);
        }
        if let Some((saved, status)) = self.requests.get(&(client.into(), id.into())) {
            return Ok(if *saved == digest {
                status.clone()
            } else {
                DirectoryRequestStatus::Conflict
            });
        }
        let mut pending = DirectoryRequestStatus::Unknown;
        for (entry, cmd) in self.pending_commands() {
            if let StoredCommand::Request(saved) = request::decode(cmd)? {
                if saved.client == client && saved.id == id {
                    if super::directory_command_digest(&saved.command)? == digest {
                        pending = DirectoryRequestStatus::Pending {
                            index: entry.index,
                            term: entry.term,
                        };
                    } else if pending == DirectoryRequestStatus::Unknown {
                        return Ok(DirectoryRequestStatus::Conflict);
                    }
                }
            }
        }
        Ok(pending)
    }
    /// Submit conditional ownership metadata in the caller's trusted identity.
    /// Network callers use OwnershipClient, which binds it to transport identity.
    pub fn submit_ownership(
        &mut self,
        client: &str,
        id: &str,
        command: &super::ownership::OwnershipCommand,
    ) -> Result<super::ownership::OwnershipStatus, DurableDirectoryError> {
        self.check()?;
        let bytes = super::ownership::encode(client, id, command)?;
        self.submit_ownership_bytes(client, id, command.digest()?, bytes)
    }
    /// Submit a fenced write. Cached results reflect this replica's applied
    /// prefix. The network client obtains a quorum barrier before this lookup.
    pub fn write_in_window(
        &mut self,
        client: &str,
        window: u64,
        id: &str,
        command: &super::ownership::OwnershipCommand,
    ) -> Result<super::ownership::OwnershipStatus, DurableDirectoryError> {
        self.check()?;
        let bytes = super::ownership::window::encode(client, window, id, command)?;
        self.check_window_room(
            Domain::ShardWrites(super::ownership::window::scope(command.resource())),
            client,
        )?;
        let key = super::ownership::window::key(command.resource(), window, id);
        self.submit_ownership_bytes(client, &key, command.digest()?, bytes)
    }
    /// Submit one shard-host transition. Once a later transition replaces its
    /// result, Retired proves the source generation is spent. A caller that
    /// lost a release response can inspect current ownership before cleanup.
    pub fn submit_shard_control(
        &mut self,
        client: &str,
        nonce: &str,
        command: &super::ownership::OwnershipCommand,
    ) -> Result<super::ownership::OwnershipStatus, DurableDirectoryError> {
        self.submit_shard_transition(client, nonce, command, false)
    }
    pub(super) fn submit_shard_transition(
        &mut self,
        client: &str,
        nonce: &str,
        command: &super::ownership::OwnershipCommand,
        takeover: bool,
    ) -> Result<super::ownership::OwnershipStatus, DurableDirectoryError> {
        use super::ownership::control;
        self.check()?;
        let bytes = control::encode(client, nonce, command, takeover)?;
        let key = control::key(command.resource(), control::generation(command)?);
        let digest = Sha256::digest(&bytes).into();
        if let Some(status) = self
            .ownership
            .shard_control_status(client, &key, digest, command, takeover)?
        {
            return Ok(status);
        }
        self.submit_ownership_bytes(client, &key, digest, bytes)
    }
    fn check_window_room(&self, domain: Domain, client: &str) -> Result<(), DurableDirectoryError> {
        let pending = &self.raft.log()[(self.applied - self.raft.snapshot_index()) as usize..];
        let free = self.floors.free_window_slots();
        if self.floors.contains(domain, client) || pending.len() < free {
            return Ok(());
        }
        let mut reservations = HashSet::new();
        for (_, cmd) in self.pending_commands() {
            let scope = match request::decode(cmd)? {
                StoredCommand::Retire(r) if matches!(r.domain, Domain::ShardWrites(_)) => {
                    (r.domain, r.client)
                }
                StoredCommand::Ownership(r) if r.id.starts_with('\0') => (
                    Domain::ShardWrites(super::ownership::window::scope(r.command.resource())),
                    r.client,
                ),
                _ => continue,
            };
            if scope.0 == domain && scope.1 == client {
                return Ok(());
            }
            if !self.floors.contains(scope.0, &scope.1) {
                reservations.insert(scope);
            }
        }
        if reservations.len() >= free {
            return Err(DirectoryApplyError::Capacity.into());
        }
        Ok(())
    }
    fn submit_ownership_bytes(
        &mut self,
        client: &str,
        id: &str,
        digest: [u8; 32],
        bytes: Vec<u8>,
    ) -> Result<super::ownership::OwnershipStatus, DurableDirectoryError> {
        use super::ownership::OwnershipStatus;
        let status = self.lookup_ownership_status(client, id, digest)?;
        match &status {
            OwnershipStatus::Applied { .. }
            | OwnershipStatus::Conflict
            | OwnershipStatus::Retired => return Ok(status),
            OwnershipStatus::Pending { term, .. } => {
                if self.role() != Role::Leader {
                    return Err(
                        RaftStorageError::NotLeader(self.leader_hint().map(str::to_owned)).into(),
                    );
                }
                if *term == self.current_term() {
                    return Ok(status);
                }
            }
            OwnershipStatus::Unknown => {}
        }
        self.raft.propose_with_reserve(bytes, MAINTENANCE_ROOM)?;
        self.apply_pending()?;
        self.lookup_ownership_status(client, id, digest)
    }
    /// Positive Applied proves that invocation committed. Unknown/Pending are
    /// local observations and do not establish absence or current ownership.
    pub fn ownership_status(
        &self,
        client: &str,
        id: &str,
        digest: [u8; 32],
    ) -> Result<super::ownership::OwnershipStatus, DurableDirectoryError> {
        self.check()?;
        request::identity(client, id)?;
        self.lookup_ownership_status(client, id, digest)
    }
    fn lookup_ownership_status(
        &self,
        client: &str,
        id: &str,
        digest: [u8; 32],
    ) -> Result<super::ownership::OwnershipStatus, DurableDirectoryError> {
        use super::ownership::OwnershipStatus;
        if self.floors.ownership_retired(client, id) {
            return Ok(OwnershipStatus::Retired);
        }
        if let Some(status) = self.ownership.status(client, id, digest) {
            return Ok(status);
        }
        let mut pending = OwnershipStatus::Unknown;
        for (entry, cmd) in self.pending_commands() {
            if let StoredCommand::Ownership(saved) = request::decode(cmd)? {
                if saved.client == client && saved.id == id {
                    if saved.digest == digest {
                        pending = OwnershipStatus::Pending {
                            index: entry.index,
                            term: entry.term,
                        };
                    } else if pending == OwnershipStatus::Unknown {
                        return Ok(OwnershipStatus::Conflict);
                    }
                }
            }
        }
        Ok(pending)
    }
    /// A coherent local applied view, including on followers. Not a quorum read.
    pub fn query_local(&self, query: &DirQuery) -> Result<Option<DirEntry>, DurableDirectoryError> {
        self.check()?;
        Ok(self.sm.query(query))
    }
    pub fn begin_linear_read(
        &mut self,
        query: &DirQuery,
    ) -> Result<DirectoryReadTicket, DurableDirectoryError> {
        self.check()?;
        super::validate_query(query)?;
        Ok(DirectoryReadTicket {
            read: self.begin_quorum_read()?,
            query: query.clone(),
        })
    }
    pub(super) fn begin_quorum_read(
        &mut self,
    ) -> Result<crate::raft::ReadTicket, DurableDirectoryError> {
        self.check()?;
        let read = self.raft.begin_read()?;
        if self.raft.last_log_term() != self.current_term() {
            self.raft
                .propose_with_reserve(request::READ_BARRIER.to_vec(), RETIREMENT_ROOM)?;
            self.apply_pending()?;
        }
        Ok(read)
    }
    /// None means pending, not a successful missing-key read. Some(entry=None)
    /// is a quorum-confirmed absent result. Term/role loss fails this invocation.
    pub fn poll_linear_read(
        &self,
        ticket: &mut DirectoryReadTicket,
    ) -> Result<Option<DirectoryRead>, DurableDirectoryError> {
        Ok(self
            .poll_quorum_read(&mut ticket.read)?
            .map(|index| self.directory_view(&ticket.query, index, ticket.read.term())))
    }
    pub(super) fn poll_quorum_read(
        &self,
        ticket: &mut crate::raft::ReadTicket,
    ) -> Result<Option<u64>, DurableDirectoryError> {
        self.check()?;
        Ok(self.raft.poll_read(ticket, self.applied)?)
    }
    pub(super) fn directory_view(
        &self,
        query: &DirQuery,
        barrier_index: u64,
        term: u64,
    ) -> DirectoryRead {
        DirectoryRead {
            entry: self.sm.query(query),
            barrier_index,
            applied_index: self.applied,
            term,
        }
    }
    pub(super) fn ownership_view(
        &self,
        resource: &str,
        view: super::ownership::View,
        term: u64,
    ) -> super::ownership::OwnershipStatus {
        super::ownership::OwnershipStatus::Applied {
            index: self.applied,
            term,
            outcome: self.ownership.view(resource, view),
        }
    }
    /// Materialize the complete map on explicit inspection. Normal reads and
    /// subscription updates use the compact index directly.
    pub fn state_local(&self) -> Result<&DirectorySm, DurableDirectoryError> {
        self.check()?;
        Ok(self.state_view.get_or_init(|| DirectorySm {
            nodes: self.sm.nodes.materialize(),
            borders: self.sm.borders.clone(),
            key_index: self.sm.key_index.clone(),
            version: self.sm.version,
        }))
    }
    pub(super) fn resident_state(
        &self,
    ) -> Result<&DirectoryState<CompactNodes>, DurableDirectoryError> {
        self.check()?;
        Ok(&self.sm)
    }
    fn apply_command(&mut self, command: DirCmd) {
        self.state_view.take();
        self.sm.apply_validated(command);
    }
    pub fn proposal_status(
        &self,
        receipt: &DurableDirectoryProposal,
    ) -> Result<DurableDirectoryStatus, DurableDirectoryError> {
        self.check()?;
        if !Arc::ptr_eq(&self.identity, &receipt.identity) {
            return Ok(DurableDirectoryStatus::Foreign);
        }
        match receipt.decision.load(Ordering::Relaxed) {
            1 => return Ok(DurableDirectoryStatus::Applied),
            2 => return Ok(DurableDirectoryStatus::Conflict),
            3 => return Ok(DurableDirectoryStatus::Compacted),
            _ => {}
        }
        if receipt.index <= self.raft.snapshot_index() {
            return Ok(DurableDirectoryStatus::Compacted);
        }
        let slot = (receipt.index - self.raft.snapshot_index() - 1) as usize;
        let Some(entry) = self.raft.log().get(slot) else {
            return Ok(DurableDirectoryStatus::Conflict);
        };
        if entry.term != receipt.term
            || self
                .raft
                .application_bytes(&entry.cmd)
                .is_none_or(|cmd| Sha256::digest(cmd)[..] != receipt.digest)
        {
            return Ok(DurableDirectoryStatus::Conflict);
        }
        Ok(if self.applied >= receipt.index {
            DurableDirectoryStatus::Applied
        } else {
            DurableDirectoryStatus::Pending
        })
    }
    pub fn role(&self) -> Role {
        if self.is_closed() {
            Role::Follower
        } else {
            self.raft.role()
        }
    }
    pub fn current_term(&self) -> Term {
        self.raft.current_term()
    }
    pub fn leader_hint(&self) -> Option<&str> {
        if self.is_closed() {
            None
        } else {
            self.raft.leader_hint()
        }
    }
    pub fn applied_index(&self) -> LogIndex {
        self.applied
    }
    pub fn is_closed(&self) -> bool {
        self.failure.is_some() || self.raft.is_closed()
    }
    pub(super) fn failure_reason(&self) -> Option<&str> {
        self.failure
            .as_deref()
            .or_else(|| self.raft.failure_reason())
    }
    fn check(&self) -> Result<(), DurableDirectoryError> {
        if self.is_closed() {
            Err(DurableDirectoryError::Closed)
        } else {
            Ok(())
        }
    }
    fn pending_commands(&self) -> impl Iterator<Item = (&crate::raft::LogEntry, &[u8])> {
        self.raft.log()[(self.applied - self.raft.snapshot_index()) as usize..]
            .iter()
            .filter_map(|e| self.raft.application_bytes(&e.cmd).map(|cmd| (e, cmd)))
    }
    fn apply_pending(&mut self) -> Result<(), DurableDirectoryError> {
        if let Some(snapshot) = self.raft.pending_snapshot()? {
            let restored = match checkpoint::decode(snapshot) {
                Ok(restored) => restored,
                Err(error) => {
                    self.failure = Some(error.to_string());
                    return Err(error.into());
                }
            };
            let (index, term) = (snapshot.index, snapshot.term);
            self.state_view.take();
            self.sm = restored.sm;
            self.requests = restored.requests;
            self.floors = restored.floors;
            self.ownership = restored.ownership;
            self.applied = index;
            self.applied_command_bytes = 0;
            self.last_snapshot_attempt = index;
            self.receipts.retain(|position, proofs| {
                if *position > index {
                    return true;
                }
                for proof in proofs {
                    if let Some(decision) = proof.decision.upgrade() {
                        decision.store(3, Ordering::Relaxed);
                    }
                }
                false
            });
            self.raft.snapshot_applied(index, term)?;
        }
        let commands = match self.prepare_requests() {
            Ok(commands) => commands,
            Err(e) => {
                self.failure = Some(e.to_string());
                return Err(e);
            }
        };
        let entries = self.raft.committed()?;
        let mut retired = false;
        for (entry, cmd) in entries.iter().zip(commands) {
            if let Some(proofs) = self.receipts.remove(&entry.index) {
                for proof in proofs {
                    if let Some(decision) = proof.decision.upgrade() {
                        let matches = proof.term == entry.term
                            && Sha256::digest(&entry.cmd)[..] == proof.digest;
                        decision.store(if matches { 1 } else { 2 }, Ordering::Relaxed);
                    }
                }
            }
            match cmd {
                StoredCommand::Retire(retirement) => {
                    let domain = retirement.domain;
                    if self.floors.advance(retirement)? {
                        retired = true;
                        match domain {
                            Domain::Directory => self
                                .requests
                                .retain(|(client, id), _| !self.floors.retired(domain, client, id)),
                            Domain::Ownership | Domain::ShardWrites(_) => {
                                self.ownership.prune(&self.floors)
                            }
                        }
                    }
                }
                StoredCommand::ReadBarrier => {}
                StoredCommand::Ownership(request) => {
                    if let Some((scope, _, _)) = super::ownership::window::parts(&request.id) {
                        self.floors.reserve_window(scope, &request.client)?;
                    }
                    if !self.floors.ownership_retired(&request.client, &request.id) {
                        self.ownership.apply(request, entry.index, entry.term);
                    }
                }
                StoredCommand::Plain(command) => self.apply_command(command),
                StoredCommand::Request(request) => {
                    if self
                        .floors
                        .retired(Domain::Directory, &request.client, &request.id)
                    {
                        continue;
                    }
                    let key = (request.client, request.id);
                    if let std::collections::hash_map::Entry::Vacant(slot) =
                        self.requests.entry(key)
                    {
                        let digest = super::directory_command_digest(&request.command)?;
                        self.state_view.take();
                        self.sm.apply_validated(request.command);
                        slot.insert((
                            digest,
                            DirectoryRequestStatus::Applied {
                                index: entry.index,
                                term: entry.term,
                                revision: self.sm.version,
                            },
                        ));
                    }
                    // Duplicate/conflicting IDs never run business logic twice.
                    // Status remains bound to the first committed command.
                }
            }
        }
        if self.applied < self.raft.commit_index() {
            // Configuration entries advance the absolute applied position too.
            self.applied = self.raft.commit_index();
            if self.automatic_snapshots {
                self.applied_command_bytes +=
                    entries.iter().map(|entry| entry.cmd.len()).sum::<usize>();
                self.maybe_compact(retired)?;
            }
        }
        self.receipts.retain(|index, proofs| {
            if *index <= self.applied {
                for proof in proofs {
                    if let Some(decision) = proof.decision.upgrade() {
                        decision.store(2, Ordering::Relaxed);
                    }
                }
                return false;
            }
            proofs.retain(|proof| proof.decision.strong_count() != 0);
            !proofs.is_empty()
        });
        Ok(())
    }
    fn maybe_compact(&mut self, retired: bool) -> Result<(), DurableDirectoryError> {
        let image_bytes = self.raft.snapshot().map_or(0, |s| s.data.len());
        let byte_threshold = (checkpoint::MAX_BYTES - image_bytes) / 4;
        // Large indexes amortize sorting and writing a complete image. Leave
        // at least half the 65,536-entry journal for pending replication.
        let entry_threshold = if self.compressed_snapshots {
            (self.sm.nodes.node_count() / 8).clamp(1024, 32_768) as u64
        } else {
            1024
        };
        if self.applied - self.last_snapshot_attempt >= entry_threshold
            || self.applied_command_bytes >= byte_threshold
            || (retired && !self.raft.has_room(ROOM_FOR_NEXT_WRITE))
        {
            self.try_automatic_compaction()?;
        }
        Ok(())
    }
    fn try_automatic_compaction(&mut self) -> Result<(), DurableDirectoryError> {
        self.last_snapshot_attempt = self.applied;
        self.applied_command_bytes = 0;
        match self.compact() {
            Ok(_) => Ok(()),
            // Preflight may reject an image plus its retained suffix. Today's
            // commit is still valid. Retry after more applied work frees space.
            Err(
                DurableDirectoryError::Command(DirectoryApplyError::Capacity)
                | DurableDirectoryError::Storage(RaftStorageError::Capacity),
            ) if !self.is_closed() => Ok(()),
            Err(error) => Err(error),
        }
    }
    fn prepare_requests(&self) -> Result<Vec<StoredCommand>, DurableDirectoryError> {
        let commands: Vec<_> = self
            .raft
            .pending_committed()?
            .iter()
            .map(|e| request::decode(&e.cmd))
            .collect::<Result<_, _>>()?;
        let mut new = HashSet::new();
        let mut retiring = HashMap::<&str, &str>::new();
        let mut revisions = 0u64;
        for command in &commands {
            let changes = match command {
                StoredCommand::Retire(bound) => {
                    if bound.domain == Domain::Directory {
                        let floor = retiring.entry(&bound.client).or_default();
                        *floor = (*floor).max(bound.through.as_str());
                    }
                    false
                }
                StoredCommand::ReadBarrier => false,
                StoredCommand::Ownership(_) => false,
                StoredCommand::Plain(_) => true,
                StoredCommand::Request(request) => {
                    let key = (request.client.clone(), request.id.clone());
                    !self
                        .floors
                        .retired(Domain::Directory, &request.client, &request.id)
                        && !retiring
                            .get(request.client.as_str())
                            .is_some_and(|floor| request.id.as_str() <= *floor)
                        && !self.requests.contains_key(&key)
                        && new.insert(key)
                }
            };
            revisions += u64::from(changes);
        }
        self.sm
            .version
            .checked_add(revisions)
            .ok_or(DirectoryApplyError::RevisionExhausted)?;
        Ok(commands)
    }
}
