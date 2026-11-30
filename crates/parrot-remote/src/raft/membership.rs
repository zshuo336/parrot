// SPDX-License-Identifier: AGPL-3.0-only
use super::{Clock, LogEntry, LogIndex, NodeId, RaftNode, Role};
use sha2::{Digest, Sha256};
use std::sync::Arc;

// Only opt-in groups use these tags. Ordinary opaque application commands
// (including commands that begin with these bytes) are always escaped.
const DATA: u8 = 0;
const JOINT: u8 = 1;
const FINAL: u8 = 2;
const MAX_MEMBERS: usize = 256;
pub(super) fn application_bytes(framed: bool, record: &[u8]) -> Option<&[u8]> {
    if framed {
        record.strip_prefix(&[DATA])
    } else {
        Some(record)
    }
}

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MembershipError {
    #[error("invalid voter set or node outside the replication roster")]
    Invalid,
    #[error("membership changes require a reconfigurable group")]
    Fixed,
    #[error("membership change requires the current voting leader")]
    NotLeader,
    #[error(
        "commit a current-term entry and the preceding configuration before changing membership"
    )]
    Uncommitted,
    #[error("unexpected membership phase")]
    Phase,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VoterConfiguration {
    voters: Vec<NodeId>,
    incoming: Option<Vec<NodeId>>,
}
impl VoterConfiguration {
    pub fn voters(&self) -> &[NodeId] {
        &self.voters
    }
    pub fn incoming(&self) -> Option<&[NodeId]> {
        self.incoming.as_deref()
    }
    fn includes(&self, id: &str) -> bool {
        self.voters.iter().any(|p| p == id)
            || self
                .incoming
                .as_ref()
                .is_some_and(|s| s.iter().any(|p| p == id))
    }
    pub(super) fn quorum(&self, voted: impl Fn(&NodeId) -> bool) -> bool {
        let majority = |set: &[NodeId]| set.iter().filter(|id| voted(id)).count() > set.len() / 2;
        majority(&self.voters) && self.incoming.as_deref().is_none_or(majority)
    }
    pub(super) fn matched(&self, index: impl Fn(&NodeId) -> LogIndex) -> LogIndex {
        let majority = |set: &[NodeId]| {
            let mut indexes: Vec<_> = set.iter().map(&index).collect();
            *indexes.select_nth_unstable((set.len() - 1) / 2).1
        };
        let old = majority(&self.voters);
        self.incoming
            .as_deref()
            .map_or(old, |new| old.min(majority(new)))
    }
}

type Change = (LogIndex, VoterConfiguration);
pub(super) struct MembershipLog {
    roster: Vec<NodeId>,
    pub(super) binding: [u8; 32],
    base: VoterConfiguration,
    changes: Vec<Change>,
}
fn canonical(ids: &mut [NodeId]) -> Result<(), MembershipError> {
    if ids.is_empty()
        || ids.len() > MAX_MEMBERS
        || ids
            .iter()
            .any(|id| id.is_empty() || id.len() > 1024 || id.chars().any(char::is_control))
    {
        return Err(MembershipError::Invalid);
    }
    ids.sort();
    if ids.windows(2).any(|p| p[0] == p[1]) {
        return Err(MembershipError::Invalid);
    }
    Ok(())
}
impl MembershipLog {
    pub(super) fn position(&self, base: LogIndex) -> LogIndex {
        self.changes.last().map_or(base, |(at, _)| *at)
    }
    fn new(roster: Vec<NodeId>, voters: Vec<NodeId>) -> Self {
        let mut binding = Sha256::new();
        binding.update(b"parrot:raft:voter-roster#v1");
        for set in [&roster, &voters] {
            binding.update((set.len() as u32).to_le_bytes());
            for id in set {
                binding.update((id.len() as u32).to_le_bytes());
                binding.update(id.as_bytes());
            }
        }
        Self {
            roster,
            binding: binding.finalize().into(),
            base: VoterConfiguration {
                voters,
                incoming: None,
            },
            changes: Vec::new(),
        }
    }
    fn at(&self, index: LogIndex) -> &VoterConfiguration {
        let keep = self.changes.partition_point(|(at, _)| *at <= index);
        self.changes[..keep].last().map_or(&self.base, |(_, c)| c)
    }
    pub(super) fn snapshot_header(&self, index: LogIndex) -> Vec<u8> {
        let bytes = bincode::serde::encode_to_vec(self.at(index), bincode::config::standard())
            .expect("bounded configuration encodes into memory");
        let mut header = Vec::with_capacity(44 + bytes.len());
        header.extend_from_slice(b"PRVOTE01");
        header.extend_from_slice(&self.binding);
        header.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        header.extend(bytes);
        header
    }
    pub(super) fn decode_header(
        &self,
        wire: &[u8],
        matching: Option<LogIndex>,
    ) -> Option<(usize, VoterConfiguration)> {
        if wire.get(..8)? != b"PRVOTE01" || wire.get(8..40)? != self.binding {
            return None;
        }
        let size = u32::from_le_bytes(wire.get(40..44)?.try_into().ok()?) as usize;
        let end = 44usize.checked_add(size)?;
        let config: VoterConfiguration = parrot_api::message::serde_remote_deserialize_with_limits(
            wire.get(44..end)?,
            parrot_api::message::RemoteDecodeLimits {
                max_payload_bytes: 2 * MAX_MEMBERS * 1030 + 16,
                max_depth: 8,
                max_values: 2 * MAX_MEMBERS + 16,
            },
        )
        .ok()?;
        if !self.valid_set(&config.voters)
            || config
                .incoming
                .as_ref()
                .is_some_and(|v| !self.valid_set(v) || v == &config.voters)
            || matching.is_some_and(|i| self.at(i) != &config)
        {
            return None;
        }
        Some((end, config))
    }
    pub(super) fn install_base(
        &mut self,
        index: LogIndex,
        config: VoterConfiguration,
        retain_suffix: bool,
    ) {
        self.base = config;
        self.changes.retain(|(at, _)| retain_suffix && *at > index);
    }
    pub(super) fn compact(&mut self, index: LogIndex) {
        self.install_base(index, self.at(index).clone(), true);
    }
    pub(super) fn removal_committed(&self, id: &str, index: LogIndex) -> bool {
        !self.active().includes(id) && self.changes.last().is_some_and(|(at, _)| *at <= index)
    }
    pub(super) fn active(&self) -> &VoterConfiguration {
        self.changes.last().map_or(&self.base, |(_, config)| config)
    }
    fn valid_set(&self, ids: &[NodeId]) -> bool {
        !ids.is_empty()
            && ids.len() <= MAX_MEMBERS
            && ids.windows(2).all(|p| p[0] < p[1])
            && ids.iter().all(|id| self.roster.binary_search(id).is_ok())
    }
    // Validate the prospective suffix before changing either the log or the
    // quorum. A matching heartbeat preserves later, locally stored entries.
    pub(super) fn replacement(
        &self,
        after: LogIndex,
        entries: &[LogEntry],
    ) -> Result<(usize, Vec<Change>), MembershipError> {
        let keep = self.changes.partition_point(|(index, _)| *index <= after);
        let mut active = self.changes[..keep].last().map_or(&self.base, |(_, c)| c);
        let mut added = Vec::new();
        for entry in entries {
            let configuration = match entry.cmd.split_first() {
                Some((&DATA, _)) => continue,
                Some((&JOINT, bytes)) if active.incoming.is_none() => {
                    let voters: Vec<NodeId> =
                        parrot_api::message::serde_remote_deserialize_with_limits(
                            bytes,
                            parrot_api::message::RemoteDecodeLimits {
                                max_payload_bytes: MAX_MEMBERS * 1030,
                                max_depth: 4,
                                max_values: MAX_MEMBERS + 8,
                            },
                        )
                        .map_err(|_| MembershipError::Invalid)?;
                    if !self.valid_set(&voters) || voters == active.voters {
                        return Err(MembershipError::Invalid);
                    }
                    VoterConfiguration {
                        voters: active.voters.clone(),
                        incoming: Some(voters),
                    }
                }
                Some((&FINAL, [])) => VoterConfiguration {
                    voters: active.incoming.clone().ok_or(MembershipError::Phase)?,
                    incoming: None,
                },
                _ => return Err(MembershipError::Invalid),
            };
            added.push((entry.index, configuration));
            active = &added.last().expect("just appended").1;
        }
        Ok((keep, added))
    }
    pub(super) fn replace(&mut self, keep: usize, added: Vec<Change>) -> bool {
        let changed = keep != self.changes.len() || !added.is_empty();
        self.changes.truncate(keep);
        self.changes.extend(added);
        changed
    }
}

impl RaftNode {
    /// Start a fresh in-memory group with preprovisioned replication routes.
    /// Every participant must use the same initial voters and full roster.
    /// Nonvoters receive the log and cannot campaign. For disk recovery use
    /// [`super::DurableRaft::open_reconfigurable`].
    pub fn new_reconfigurable(
        id: impl Into<String>,
        mut voters: Vec<NodeId>,
        mut roster: Vec<NodeId>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, MembershipError> {
        let id = id.into();
        canonical(&mut voters)?;
        canonical(&mut roster)?;
        if roster.binary_search(&id).is_err()
            || voters.iter().any(|v| roster.binary_search(v).is_err())
        {
            return Err(MembershipError::Invalid);
        }
        let mut node = Self::new(id, roster.clone(), clock);
        node.membership = Some(MembershipLog::new(roster, voters));
        Ok(node)
    }
    pub fn voter_configuration(&self) -> Option<&VoterConfiguration> {
        self.membership.as_ref().map(MembershipLog::active)
    }
    pub(super) fn can_vote(&self, id: &str) -> bool {
        self.voter_configuration().is_none_or(|c| c.includes(id))
    }
    pub(super) fn election_won(&self) -> bool {
        self.voter_configuration().map_or_else(
            || self.votes_received.len() >= self.quorum(),
            |c| c.quorum(|id| self.votes_received.contains(id)),
        )
    }
    fn change_ready(&self) -> Result<&MembershipLog, MembershipError> {
        let m = self.membership.as_ref().ok_or(MembershipError::Fixed)?;
        if self.role != Role::Leader || !self.can_vote(&self.id) {
            return Err(MembershipError::NotLeader);
        }
        if self.term_at(self.commit_index) != Some(self.current_term)
            || m.changes
                .last()
                .is_some_and(|(index, _)| *index > self.commit_index)
        {
            return Err(MembershipError::Uncommitted);
        }
        Ok(m)
    }
    /// Append the joint phase. The returned index proves local admission.
    pub fn begin_membership_change(
        &mut self,
        next: Vec<NodeId>,
    ) -> Result<LogIndex, MembershipError> {
        let entry = self.prepare_configuration(Some(next))?;
        self.append_configuration(entry)
    }
    /// Append the final phase once both majorities have committed the joint phase.
    pub fn finish_membership_change(&mut self) -> Result<LogIndex, MembershipError> {
        let entry = self.prepare_configuration(None)?;
        self.append_configuration(entry)
    }
    pub(super) fn prepare_configuration(
        &self,
        next: Option<Vec<NodeId>>,
    ) -> Result<LogEntry, MembershipError> {
        let m = self.change_ready()?;
        let cmd = match (next, m.active().incoming.is_some()) {
            (Some(mut next), false) => {
                canonical(&mut next)?;
                if !m.valid_set(&next) || next == m.active().voters {
                    return Err(MembershipError::Invalid);
                }
                let mut cmd = vec![JOINT];
                bincode::serde::encode_into_std_write(next, &mut cmd, bincode::config::standard())
                    .map_err(|_| MembershipError::Invalid)?;
                cmd
            }
            (None, true) => vec![FINAL],
            _ => return Err(MembershipError::Phase),
        };
        Ok(LogEntry {
            term: self.current_term,
            index: self
                .last_log_index()
                .checked_add(1)
                .ok_or(MembershipError::Invalid)?,
            cmd,
        })
    }
    pub(super) fn append_configuration(
        &mut self,
        entry: LogEntry,
    ) -> Result<LogIndex, MembershipError> {
        let after = self.last_log_index();
        let m = self.membership.as_mut().expect("validated group");
        let (keep, change) = m.replacement(after, std::slice::from_ref(&entry))?;
        m.replace(keep, change);
        self.invalidate_membership_reads();
        Ok(self.append_proposal(entry))
    }
    pub(super) fn invalidate_membership_reads(&mut self) {
        self.reads.invalidate_configuration();
        self.outbox
            .retain(|(_, rpc)| !matches!(rpc, super::RaftRpc::ReadIndex { .. }));
    }
    pub(super) fn application_entry(&self, entry: &LogEntry) -> Option<LogEntry> {
        let data = application_bytes(self.membership.is_some(), &entry.cmd)?;
        Some(LogEntry {
            index: entry.index,
            term: entry.term,
            cmd: data.to_vec(),
        })
    }
    pub(super) fn record_applied_prefix(&mut self) {
        let entries = self
            .entries_between(self.last_applied, self.commit_index)
            .iter()
            .filter_map(|e| self.application_entry(e))
            .collect::<Vec<_>>();
        self.pending_apply.extend(entries);
        self.last_applied = self.commit_index;
    }
    pub(super) fn encode_data(&self, data: Vec<u8>) -> Vec<u8> {
        if self.membership.is_none() {
            return data;
        }
        let mut bytes = Vec::with_capacity(1 + data.len());
        bytes.push(DATA);
        bytes.extend(data);
        bytes
    }
}
