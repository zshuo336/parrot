//! Negotiated, generation-owned remote mirror sessions. Opening a session never
//! installs a policy. An old apply cannot resurrect a retired session, even when
//! its owner name has been reused. Retirement receipts await workers and encoders.
use crate::mirror::{
    RetireMirrors, WireMirrorGroup, WireMirrorOptions, WireMirrorPolicy, WireMirrorRegistry,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
pub mod path_journal;
pub mod path_target;
mod receipt_archive;
mod receipt_packing;
mod receipts;
pub(crate) mod target;
pub mod target_journal;
pub use target::MirrorTarget;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MirrorSessionId {
    pub incarnation: [u8; 16],
    pub sequence: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MirrorPlaybackScope {
    pub session: MirrorSessionId,
    pub revision: u64,
    pub source_prefix: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorPolicySpec {
    pub source_prefix: String,
    pub shadow_path: String,
    pub capacity: u32,
    pub max_message_bytes: u32,
    pub max_pending_bytes: u32,
    pub delivery_timeout_ms: u32,
}
impl MirrorPolicySpec {
    pub fn new(source: impl Into<String>, shadow: impl Into<String>) -> Self {
        Self {
            source_prefix: source.into(),
            shadow_path: shadow.into(),
            capacity: 256,
            max_message_bytes: 1024 * 1024,
            max_pending_bytes: 8 * 1024 * 1024,
            delivery_timeout_ms: 100,
        }
    }
    fn expand(&self) -> Result<(WireMirrorPolicy, WireMirrorOptions), String> {
        let policy = WireMirrorPolicy::new(&self.source_prefix, &self.shadow_path);
        let options = WireMirrorOptions {
            capacity: self.capacity as usize,
            max_message_bytes: self.max_message_bytes as usize,
            max_pending_bytes: self.max_pending_bytes as usize,
            delivery_timeout: Duration::from_millis(self.delivery_timeout_ms.into()),
        };
        policy.validate().map_err(|e| e.to_string())?;
        options.validate().map_err(|e| e.to_string())?;
        Ok((policy, options))
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MirrorControl {
    Open {
        owner: String,
    },
    Apply {
        session: MirrorSessionId,
        revision: u64,
        policies: Vec<MirrorPolicySpec>,
    },
    Status {
        session: MirrorSessionId,
    },
    Close {
        session: MirrorSessionId,
    },
    /// Read the next allocation slot without allocating resources.
    Candidate,
    /// Compare-and-create a specific slot. Retired slots can never reopen.
    Allocate {
        owner: String,
        session: MirrorSessionId,
    },
    TargetCandidate,
    BindTarget {
        session: MirrorSessionId,
        target: MirrorTarget,
    },
    RetireTarget {
        session: MirrorSessionId,
        target: MirrorTarget,
    },
    InspectTarget {
        session: MirrorSessionId,
        target: MirrorTarget,
    },
    /// Fence new copies and verify the admissions of an unleased revision.
    ConfirmLegacyAdmissions {
        session: MirrorSessionId,
        owner: String,
        policies: Vec<MirrorPolicySpec>,
    },
    /// Read only the state projection captured by an active target binding.
    ReadTargetState {
        session: MirrorSessionId,
        target: MirrorTarget,
        view_id: Option<uuid::Uuid>,
    },
    SourcePlayback {
        scope: MirrorPlaybackScope,
        command: crate::mirror::MirrorPlaybackCommand,
        expected_released: Option<u64>,
    },
}
impl MirrorControl {
    /// Reject a reply for another operation or generation. Transport callback
    /// correlation alone cannot prove that a policy revision was applied.
    pub(crate) fn accepts(&self, reply: &MirrorControlReply) -> bool {
        match (self, reply) {
            (
                Self::SourcePlayback {
                    scope,
                    command,
                    expected_released,
                },
                MirrorControlReply::Playback {
                    scope: actual,
                    playback,
                },
            ) => scope == actual && playback.confirms(*command, *expected_released),
            (
                Self::ReadTargetState {
                    session,
                    target,
                    view_id,
                },
                MirrorControlReply::TargetState {
                    session: actual,
                    target: bound,
                    business_state,
                },
            ) => {
                session == actual
                    && target == bound
                    && business_state.as_ref().is_none_or(|v| {
                        v.value.len() <= parrot_api::published_state::StatePublisher::MAX_BYTES
                    })
                    && view_id
                        .is_none_or(|id| business_state.as_ref().is_some_and(|v| v.view_id == id))
            }
            (
                Self::ConfirmLegacyAdmissions { session, .. },
                MirrorControlReply::LegacyAdmissions {
                    session: actual, ..
                },
            ) => session == actual,
            (
                Self::BindTarget { session, .. } | Self::InspectTarget { session, .. },
                MirrorControlReply::Retired { session: id },
            ) => session == id,
            (Self::TargetCandidate, MirrorControlReply::Candidate { session }) => {
                session.sequence != 0
            }
            (
                Self::BindTarget { session, target } | Self::InspectTarget { session, target },
                MirrorControlReply::BoundTarget {
                    session: id,
                    target: actual,
                },
            ) => session == id && target == actual,
            (Self::RetireTarget { session, .. }, MirrorControlReply::Retired { session: id }) => {
                session == id
            }
            (Self::Candidate, MirrorControlReply::Candidate { session }) => session.sequence != 0,
            (
                Self::Allocate { owner, session },
                MirrorControlReply::Session {
                    owner: actual,
                    session: id,
                    ..
                },
            ) => owner == actual && session == id,
            (
                Self::Open { owner },
                MirrorControlReply::Session {
                    session,
                    owner: actual,
                    ..
                },
            ) => owner == actual && session.sequence != 0,
            (
                Self::Apply {
                    session,
                    revision,
                    policies,
                },
                MirrorControlReply::Session {
                    session: actual,
                    revision: applied,
                    policies: installed,
                    phase: MirrorSessionPhase::Active,
                    ..
                },
            ) => session == actual && revision == applied && policies == installed,
            (
                Self::Status { session },
                reply @ (MirrorControlReply::Session { .. } | MirrorControlReply::Retired { .. }),
            ) => *session == reply.session(),
            (Self::Close { session }, MirrorControlReply::Retired { session: actual }) => {
                session == actual
            }
            _ => false,
        }
    }
    pub(crate) fn required_capabilities(&self) -> u32 {
        crate::handshake::caps::MIRROR_CONTROL
            | if matches!(self, Self::Apply {policies,..} if policies.iter().any(|p| crate::mirror::is_remote_shadow(&p.shadow_path)))
            {
                crate::handshake::caps::MIRROR_SHADOW | crate::handshake::caps::TELL_COMPLETION
            } else {
                0
            }
            | if matches!(self, Self::Candidate | Self::Allocate { .. }) {
                crate::handshake::caps::MIRROR_ALLOCATION
            } else {
                0
            }
    }
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::SourcePlayback {
                scope,
                command,
                expected_released,
            } => {
                use crate::mirror::MirrorPlaybackCommand;
                if scope.session.sequence == 0
                    || scope.revision == 0
                    || scope.source_prefix.len() > 4096
                    || !parrot_config::actor_acl::canonical_actor_path(&scope.source_prefix)
                {
                    return Err("invalid mirror playback scope".into());
                }
                if matches!(command, MirrorPlaybackCommand::Step) != expected_released.is_some() {
                    return Err("only step requires the observed release count".into());
                }
                if matches!(command, MirrorPlaybackCommand::Slow(0 | 60001..)) {
                    return Err("delay must be 1..=60000 milliseconds".into());
                }
                Ok(())
            }
            Self::ConfirmLegacyAdmissions {
                session,
                owner,
                policies,
            } => {
                if session.sequence == 0
                    || owner.is_empty()
                    || owner.len() > 128
                    || owner.chars().any(char::is_control)
                    || policies.is_empty()
                    || policies.len() > 64
                {
                    return Err("invalid legacy mirror confirmation".into());
                }
                for policy in policies {
                    policy.expand()?;
                    if policy.shadow_path.starts_with("parrot-session://") {
                        return Err("legacy mirror confirmation requires unleased policies".into());
                    }
                }
                Ok(())
            }
            Self::BindTarget { session, target }
            | Self::RetireTarget { session, target }
            | Self::ReadTargetState {
                session, target, ..
            }
            | Self::InspectTarget { session, target } => {
                if session.sequence == 0 {
                    return Err("invalid mirror target slot".into());
                }
                target.validate()
            }
            Self::Open { owner } | Self::Allocate { owner, .. }
                if owner.is_empty() || owner.len() > 128 || owner.chars().any(char::is_control) =>
            {
                Err("mirror owner must contain 1..128 bytes without control characters".into())
            }
            Self::Apply {
                revision, policies, ..
            } => {
                if *revision == 0 || policies.is_empty() || policies.len() > 64 {
                    return Err(
                        "mirror apply requires a positive revision and 1..64 policies".into(),
                    );
                }
                let mut sources = std::collections::BTreeSet::new();
                for policy in policies {
                    policy.expand()?;
                    if !sources.insert(&policy.source_prefix) {
                        return Err("duplicate mirror source".into());
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MirrorSessionPhase {
    Empty,
    Active,
    Superseded,
    Closing,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MirrorControlReply {
    Session {
        session: MirrorSessionId,
        owner: String,
        revision: u64,
        phase: MirrorSessionPhase,
        policies: Vec<MirrorPolicySpec>,
    },
    Retired {
        session: MirrorSessionId,
    },
    Candidate {
        session: MirrorSessionId,
    },
    BoundTarget {
        session: MirrorSessionId,
        target: MirrorTarget,
    },
    LegacyAdmissions {
        session: MirrorSessionId,
        applied: bool,
    },
    TargetState {
        session: MirrorSessionId,
        target: MirrorTarget,
        business_state: Option<PublishedValue>,
    },
    Playback {
        scope: MirrorPlaybackScope,
        playback: crate::mirror::MirrorPlaybackSnapshot,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedValue {
    pub view_id: uuid::Uuid,
    pub value: String,
}
impl MirrorControlReply {
    pub fn session(&self) -> MirrorSessionId {
        match self {
            Self::Playback { scope, .. } => scope.session,
            Self::Session { session, .. }
            | Self::Retired { session }
            | Self::Candidate { session }
            | Self::BoundTarget { session, .. }
            | Self::TargetState { session, .. }
            | Self::LegacyAdmissions { session, .. } => *session,
        }
    }
}
struct Session {
    owner: String,
    revision: u64,
    policies: Vec<MirrorPolicySpec>,
    group: Option<Arc<WireMirrorGroup>>,
    // Retain every replaced group until it has really retired; Close must also
    // join old workers/encoders, not merely the latest registry generation.
    retiring: Vec<Arc<WireMirrorGroup>>,
    retired_publication: bool,
    closing: bool,
}
struct State {
    open: bool,
    issued: u64,
    sessions: BTreeMap<u64, Session>,
    // External Close may win before a controller asks for mailbox proof.
    // Only remember owners whose complete session history never published.
    retired_empty: BTreeMap<u64, String>,
}
pub(crate) struct MirrorControlStore {
    incarnation: [u8; 16],
    state: Mutex<State>,
    receipts: Option<Arc<receipts::ReceiptLog>>,
}
impl MirrorControlStore {
    pub(crate) fn new() -> Self {
        Self {
            receipts: None,
            incarnation: *uuid::Uuid::new_v4().as_bytes(),
            state: Mutex::new(State {
                open: true,
                issued: 0,
                sessions: BTreeMap::new(),
                retired_empty: BTreeMap::new(),
            }),
        }
    }
    pub(crate) fn open_receipts(
        &mut self,
        node: &str,
        directory: &std::path::Path,
    ) -> Result<(), String> {
        self.receipts = Some(Arc::new(receipts::ReceiptLog::open(node, directory)?));
        Ok(())
    }
    fn snapshot(&self, sequence: u64, value: &Session) -> MirrorControlReply {
        let phase = if value.closing {
            MirrorSessionPhase::Closing
        } else if let Some(group) = &value.group {
            if group.is_current() {
                MirrorSessionPhase::Active
            } else {
                MirrorSessionPhase::Superseded
            }
        } else {
            MirrorSessionPhase::Empty
        };
        MirrorControlReply::Session {
            session: MirrorSessionId {
                incarnation: self.incarnation,
                sequence,
            },
            owner: value.owner.clone(),
            revision: value.revision,
            phase,
            policies: value.policies.clone(),
        }
    }
    fn check(&self, state: &State, session: MirrorSessionId) -> Result<(), String> {
        if session.incarnation != self.incarnation
            || session.sequence == 0
            || session.sequence > state.issued
        {
            Err("unknown mirror session incarnation or sequence".into())
        } else {
            Ok(())
        }
    }
    pub(crate) fn close_admission(&self) {
        let mut state = self.state.lock().unwrap();
        state.open = false;
        for session in state.sessions.values_mut() {
            session.closing = true;
        }
    }
    pub(crate) fn close(&self) {
        let mut retiring = RetireMirrors::default();
        let mut state = self.state.lock().unwrap();
        state.open = false;
        for session in state.sessions.values_mut() {
            session.closing = true;
            for group in session.group.iter().chain(&session.retiring) {
                group.retire_into(&mut retiring);
            }
        }
    }
    pub(crate) async fn execute(
        &self,
        registry: &WireMirrorRegistry,
        command: MirrorControl,
    ) -> Result<MirrorControlReply, String> {
        crate::transport::notify_safely(async {
            let Some(log) = &self.receipts else {
                return self.execute_inner(registry, command).await;
            };
            command.validate()?;
            let Some(key) = receipts::Key::for_command(&command)? else {
                return self.execute_inner(registry, command).await;
            };
            if let Some(reply) = log.lookup(&key) {
                return Ok(reply);
            }
            let reply = self.execute_inner(registry, command).await?;
            if let MirrorControlReply::LegacyAdmissions { session, .. } = &reply {
                // Confirm sealed this session. Join its exact source groups
                // before publishing evidence that can also survive a missing
                // Close request. Keep the live slot until explicit Close.
                let groups: Vec<_> = self
                    .state
                    .lock()
                    .unwrap()
                    .sessions
                    .get(&session.sequence)
                    .map(|s| s.group.iter().chain(&s.retiring).cloned().collect())
                    .unwrap_or_default();
                tokio::time::timeout(Duration::from_secs(10), async {
                    for group in groups {
                        group.close().await;
                    }
                })
                .await
                .map_err(|_| "mirror source workers still retiring")?;
            }
            if !matches!(reply, MirrorControlReply::Session { .. }) {
                log.record(key, &reply).await?;
            }
            Ok(reply)
        })
        .await
    }
    async fn execute_inner(
        &self,
        registry: &WireMirrorRegistry,
        command: MirrorControl,
    ) -> Result<MirrorControlReply, String> {
        command.validate()?;
        if let MirrorControl::ConfirmLegacyAdmissions {
            session,
            owner,
            policies,
        } = &command
        {
            let group = {
                let mut state = self.state.lock().unwrap();
                self.check(&state, *session)?;
                if !state.open {
                    return Err("mirror control is shut down".into());
                }
                let Some(value) = state.sessions.get_mut(&session.sequence) else {
                    if state.retired_empty.get(&session.sequence) == Some(owner) {
                        return Ok(MirrorControlReply::LegacyAdmissions {
                            session: *session,
                            applied: false,
                        });
                    }
                    return Err("legacy source admissions are unknown for a retired session".into());
                };
                if value.owner != *owner {
                    return Err("legacy mirror ownership or revision changed".into());
                }
                if !value.retiring.is_empty()
                    || !(value.revision == 0 && value.group.is_none()
                        || value.revision == 1
                            && value.group.is_some()
                            && value.policies == *policies)
                {
                    // An out-of-band revision can be retired without target
                    // evidence only if no revision ever published a copy.
                    if value.revision <= 1 || value.retired_publication {
                        return Err("legacy mirror ownership or revision changed".into());
                    }
                    value.closing = true;
                    for group in value.group.iter().chain(&value.retiring) {
                        group.seal();
                    }
                    if value
                        .group
                        .iter()
                        .chain(&value.retiring)
                        .any(|g| g.published())
                    {
                        return Err("legacy mirror ownership or revision changed".into());
                    }
                    return Ok(MirrorControlReply::LegacyAdmissions {
                        session: *session,
                        applied: false,
                    });
                }
                value.closing = true;
                value.group.clone()
            };
            if let Some(group) = &group {
                tokio::time::timeout(Duration::from_secs(10), group.confirm_legacy_admissions())
                    .await
                    .map_err(|_| "legacy mirror admissions still pending")??;
            }
            return Ok(MirrorControlReply::LegacyAdmissions {
                session: *session,
                applied: group.is_some(),
            });
        }
        let mut retiring = RetireMirrors::default();
        let mut finished_groups = Vec::new();
        let (id, groups) = {
            let mut state = self.state.lock().unwrap();
            if !state.open {
                return Err("mirror control is shut down".into());
            }
            match command {
                MirrorControl::ConfirmLegacyAdmissions { .. } => unreachable!(),
                MirrorControl::SourcePlayback {
                    scope,
                    command,
                    expected_released,
                } => {
                    self.check(&state, scope.session)?;
                    let session = state
                        .sessions
                        .get(&scope.session.sequence)
                        .filter(|s| !s.closing && s.revision == scope.revision)
                        .ok_or("mirror playback revision is no longer active")?;
                    let group = session
                        .group
                        .as_ref()
                        .ok_or("mirror policy is unavailable")?;
                    let playback =
                        group.control_source(&scope.source_prefix, command, expected_released)?;
                    return Ok(MirrorControlReply::Playback { scope, playback });
                }
                MirrorControl::TargetCandidate
                | MirrorControl::BindTarget { .. }
                | MirrorControl::InspectTarget { .. }
                | MirrorControl::ReadTargetState { .. }
                | MirrorControl::RetireTarget { .. } => {
                    return Err("target operation requires target ingress".into())
                }
                MirrorControl::Candidate => {
                    return Ok(MirrorControlReply::Candidate {
                        session: MirrorSessionId {
                            incarnation: self.incarnation,
                            sequence: state
                                .issued
                                .checked_add(1)
                                .ok_or("mirror session sequence exhausted")?,
                        },
                    });
                }
                MirrorControl::Allocate { owner, session } => {
                    if session.incarnation != self.incarnation || session.sequence == 0 {
                        return Err("unknown mirror allocation incarnation or sequence".into());
                    }
                    if let Some(value) = state.sessions.get(&session.sequence) {
                        if value.owner != owner {
                            return Err("mirror allocation slot belongs to another owner".into());
                        }
                        return Ok(self.snapshot(session.sequence, value));
                    }
                    if state.issued.checked_add(1) != Some(session.sequence) {
                        return Err("mirror allocation slot is retired or not next".into());
                    }
                    if state.sessions.len() >= 64 {
                        return Err("at most 64 live mirror sessions are allowed".into());
                    }
                    let value = Session {
                        owner,
                        revision: 0,
                        policies: vec![],
                        group: None,
                        retiring: vec![],
                        retired_publication: false,
                        closing: false,
                    };
                    let reply = self.snapshot(session.sequence, &value);
                    state.sessions.insert(session.sequence, value);
                    state.issued = session.sequence;
                    return Ok(reply);
                }
                MirrorControl::Open { owner } => {
                    if let Some((&sequence, session)) = state
                        .sessions
                        .iter()
                        .find(|(_, session)| session.owner == owner)
                    {
                        return Ok(self.snapshot(sequence, session));
                    }
                    if state.sessions.len() >= 64 {
                        return Err("at most 64 live mirror sessions are allowed".into());
                    }
                    let sequence = state
                        .issued
                        .checked_add(1)
                        .ok_or("mirror session sequence exhausted")?;
                    let value = Session {
                        owner,
                        revision: 0,
                        policies: vec![],
                        group: None,
                        retiring: vec![],
                        retired_publication: false,
                        closing: false,
                    };
                    let reply = self.snapshot(sequence, &value);
                    state.sessions.insert(sequence, value);
                    state.issued = sequence;
                    return Ok(reply);
                }
                MirrorControl::Status { session } => {
                    self.check(&state, session)?;
                    return Ok(state
                        .sessions
                        .get(&session.sequence)
                        .map(|value| self.snapshot(session.sequence, value))
                        .unwrap_or(MirrorControlReply::Retired { session }));
                }
                MirrorControl::Apply {
                    session,
                    revision,
                    policies,
                } => {
                    self.check(&state, session)?;
                    let value = state
                        .sessions
                        .get_mut(&session.sequence)
                        .ok_or("mirror session is retired")?;
                    if value.closing {
                        return Err("mirror session is closing".into());
                    }
                    if revision == value.revision {
                        if policies != value.policies
                            || !value.group.as_ref().is_some_and(|group| group.is_current())
                        {
                            return Err("mirror revision conflict or superseded policy".into());
                        }
                        return Ok(self.snapshot(session.sequence, value));
                    }
                    if value.revision.checked_add(1) != Some(revision) {
                        return Err("mirror revision must advance exactly once".into());
                    }
                    for group in std::mem::take(&mut value.retiring) {
                        if group.is_finished() {
                            value.retired_publication |= group.published();
                            finished_groups.push(group);
                        } else {
                            value.retiring.push(group);
                        }
                    }
                    let expanded = policies
                        .iter()
                        .map(MirrorPolicySpec::expand)
                        .collect::<Result<Vec<_>, _>>()?;
                    let group = registry
                        .replace_group_deferred(
                            value.group.as_deref(),
                            expanded,
                            &mut retiring,
                            Some(session),
                            None,
                        )
                        .map_err(|e| e.to_string())?;
                    if let Some(old) = value.group.replace(Arc::new(group)) {
                        value.retiring.push(old);
                    }
                    value.revision = revision;
                    value.policies = policies;
                    return Ok(self.snapshot(session.sequence, value));
                }
                MirrorControl::Close { session } => {
                    self.check(&state, session)?;
                    let Some(value) = state.sessions.get_mut(&session.sequence) else {
                        return Ok(MirrorControlReply::Retired { session });
                    };
                    value.closing = true;
                    let groups: Vec<_> =
                        value.group.iter().chain(&value.retiring).cloned().collect();
                    for group in &groups {
                        group.retire_into(&mut retiring);
                    }
                    (session, groups)
                }
            }
        };
        retiring.notify();
        drop(finished_groups);
        // A cancelled requester leaves Closing ownership in the store. A retry
        // joins the same groups. No mutex is held while awaiting user cleanup.
        tokio::time::timeout(Duration::from_secs(10), async {
            for group in &groups {
                group.close().await;
            }
        })
        .await
        .map_err(|_| "mirror retirement timed out; retry close".to_string())?;
        let mut state = self.state.lock().unwrap();
        let removed = state.sessions.remove(&id.sequence);
        if let Some(session) = &removed {
            if !session.retired_publication && !groups.iter().any(|g| g.published()) {
                state
                    .retired_empty
                    .insert(id.sequence, session.owner.clone());
                if state.retired_empty.len() > 64 {
                    state.retired_empty.pop_first();
                }
            }
        }
        drop(state);
        drop(removed);
        Ok(MirrorControlReply::Retired { session: id })
    }
}
impl Drop for MirrorControlStore {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod notification_contracts;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingress::LocalLookup;
    use parrot_api::types::BoxedMessage;
    #[test]
    fn playback_receipt_confirms_the_requested_action() {
        use crate::mirror::{MirrorPlaybackCommand as Action, MirrorPlaybackSnapshot};
        let scope = MirrorPlaybackScope {
            session: MirrorSessionId {
                incarnation: [1; 16],
                sequence: 1,
            },
            revision: 1,
            source_prefix: "/user/reader".into(),
        };
        let accepts = |command, expected_released, playback: &MirrorPlaybackSnapshot| {
            MirrorControl::SourcePlayback {
                scope: scope.clone(),
                command,
                expected_released,
            }
            .accepts(&MirrorControlReply::Playback {
                scope: scope.clone(),
                playback: playback.clone(),
            })
        };
        let paused = MirrorPlaybackSnapshot {
            paused: true,
            delay_ms: 0,
            waiting_type: Some("count".into()),
            waiting_type_truncated: false,
            waiting_bytes: Some(4),
            released: 3,
        };
        assert!(accepts(Action::Pause, None, &paused));
        assert!(!accepts(Action::Resume, None, &paused));
        assert!(accepts(Action::Step, Some(3), &paused));
        assert!(!accepts(Action::Step, Some(2), &paused));
        let slow = MirrorPlaybackSnapshot {
            paused: false,
            delay_ms: 100,
            ..paused.clone()
        };
        assert!(!accepts(Action::Pause, None, &slow));
        assert!(accepts(Action::Slow(100), None, &slow));
        assert!(!accepts(Action::Slow(200), None, &slow));
    }

    #[test]
    fn allocation_requires_its_own_negotiated_capability_and_exact_receipt() {
        let session = MirrorSessionId {
            incarnation: [1; 16],
            sequence: 1,
        };
        let command = MirrorControl::Allocate {
            owner: "app".into(),
            session,
        };
        assert_ne!(
            command.required_capabilities(),
            crate::handshake::caps::MIRROR_CONTROL
        );
        assert_eq!(
            MirrorControl::Candidate.required_capabilities(),
            command.required_capabilities()
        );
        let reply = MirrorControlReply::Session {
            session,
            owner: "foreign".into(),
            revision: 0,
            phase: MirrorSessionPhase::Empty,
            policies: vec![],
        };
        assert!(!command.accepts(&reply));
        assert!(
            !MirrorControl::Status { session }.accepts(&MirrorControlReply::Candidate { session })
        );
        assert!(!MirrorControl::Close { session }.accepts(&reply));
        assert!(!MirrorControl::Candidate.accepts(&MirrorControlReply::Retired { session }));
    }
    #[tokio::test]
    async fn candidate_reads_consume_no_capacity_and_allocation_is_exactly_fenced() {
        let local: Arc<dyn LocalLookup> = Arc::new(Empty);
        let registry = WireMirrorRegistry::new(&local);
        let store = MirrorControlStore::new();
        let candidate = store
            .execute(&registry, MirrorControl::Candidate)
            .await
            .unwrap();
        for _ in 0..80 {
            assert_eq!(
                store
                    .execute(&registry, MirrorControl::Candidate)
                    .await
                    .unwrap(),
                candidate
            );
        }
        let session = candidate.session();
        let mut invalid = session;
        invalid.sequence += 1;
        assert!(store
            .execute(
                &registry,
                MirrorControl::Allocate {
                    owner: "app".into(),
                    session: invalid
                }
            )
            .await
            .is_err());
        invalid = session;
        invalid.incarnation[0] ^= 1;
        assert!(store
            .execute(
                &registry,
                MirrorControl::Allocate {
                    owner: "app".into(),
                    session: invalid
                }
            )
            .await
            .is_err());
        let allocate = MirrorControl::Allocate {
            owner: "app".into(),
            session,
        };
        store.execute(&registry, allocate.clone()).await.unwrap();
        assert!(store
            .execute(
                &registry,
                MirrorControl::Allocate {
                    owner: "foreign".into(),
                    session
                }
            )
            .await
            .is_err());
        store
            .execute(&registry, MirrorControl::Close { session })
            .await
            .unwrap();
        assert!(store.execute(&registry, allocate).await.is_err());
        assert_eq!(store.state.lock().unwrap().issued, 1);
        assert!(store.state.lock().unwrap().sessions.is_empty());
        registry.close();
        registry.wait_closed().await;
    }
    struct Empty;
    #[async_trait::async_trait]
    impl LocalLookup for Empty {
        async fn lookup(&self, _: &str) -> Option<Box<dyn parrot_api::address::ActorRef>> {
            None
        }
    }
    struct Gate {
        entered: tokio::sync::Notify,
        release: Mutex<bool>,
        cv: std::sync::Condvar,
    }
    struct EncodeGate(Arc<Gate>);
    parrot_api::message::inventory::submit! {
        parrot_api::message::CodecRegistration {
            type_key: "bin:mirror-control-gated-encoder#v1", type_id: std::any::TypeId::of::<EncodeGate>(),
            encode: |message| {
                let gate=&message.downcast_ref::<EncodeGate>().unwrap().0;
                gate.entered.notify_one();
                let (release,expired)=gate.cv.wait_timeout_while(gate.release.lock().unwrap(),Duration::from_secs(5),|ready| !*ready).unwrap();
                assert!(*release && !expired.timed_out(),"encoder wall-clock watchdog");
                Ok(vec![1])
            },
            decode: |_| Ok(Box::new(()) as BoxedMessage),
        }
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_close_joins_retired_generation_encoders_before_receipt() {
        let local: Arc<dyn LocalLookup> = Arc::new(Empty);
        let registry = Arc::new(WireMirrorRegistry::new(&local));
        let store = Arc::new(MirrorControlStore::new());
        let session = store
            .execute(
                &registry,
                MirrorControl::Open {
                    owner: "app".into(),
                },
            )
            .await
            .unwrap()
            .session();
        store
            .execute(
                &registry,
                MirrorControl::Apply {
                    session,
                    revision: 1,
                    policies: vec![MirrorPolicySpec::new("/source", "/shadow")],
                },
            )
            .await
            .unwrap();
        let handle = store.state.lock().unwrap().sessions[&session.sequence]
            .group
            .as_ref()
            .unwrap()
            .handle_for("/source")
            .unwrap();
        let gate = Arc::new(Gate {
            entered: Default::default(),
            release: Mutex::new(false),
            cv: Default::default(),
        });
        let message: BoxedMessage = Box::new(EncodeGate(gate.clone()));
        let encoder = std::thread::spawn(move || handle.offer_local("/source", &message));
        tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
            .await
            .unwrap();
        store
            .execute(
                &registry,
                MirrorControl::Apply {
                    session,
                    revision: 2,
                    policies: vec![MirrorPolicySpec::new("/source", "/next")],
                },
            )
            .await
            .unwrap();
        // Retire the current group first. Otherwise a pending close may merely
        // be waiting for its worker, even if ownership of the blocked encoder's
        // replaced group was accidentally discarded.
        let current = store.state.lock().unwrap().sessions[&session.sequence]
            .group
            .clone()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), current.close())
            .await
            .unwrap();
        {
            let close = store.execute(&registry, MirrorControl::Close { session });
            tokio::pin!(close);
            assert!(
                futures::poll!(&mut close).is_pending(),
                "receipt must wait for the replaced generation's encoder"
            );
            // Dropping the polled waiter must leave ownership in the store.
        }
        assert!(
            matches!(store.execute(&registry,MirrorControl::Open{owner:"app".into()}).await.unwrap(),MirrorControlReply::Session{session:id,phase:MirrorSessionPhase::Closing,..} if id==session)
        );
        assert!(store
            .execute(
                &registry,
                MirrorControl::Apply {
                    session,
                    revision: 3,
                    policies: vec![MirrorPolicySpec::new("/source", "/next")]
                }
            )
            .await
            .is_err());
        *gate.release.lock().unwrap() = true;
        gate.cv.notify_all();
        tokio::task::spawn_blocking(move || encoder.join().unwrap())
            .await
            .unwrap();
        assert_eq!(
            store
                .execute(&registry, MirrorControl::Close { session })
                .await
                .unwrap(),
            MirrorControlReply::Retired { session }
        );
        registry.close();
        registry.wait_closed().await;
    }
    #[tokio::test]
    async fn exhausted_worker_budget_keeps_previous_revision_and_group() {
        let local: Arc<dyn LocalLookup> = Arc::new(Empty);
        let registry = WireMirrorRegistry::new(&local);
        let store = MirrorControlStore::new();
        let session = store
            .execute(
                &registry,
                MirrorControl::Open {
                    owner: "app".into(),
                },
            )
            .await
            .unwrap()
            .session();
        let command = MirrorControl::Apply {
            session,
            revision: 1,
            policies: vec![MirrorPolicySpec::new("/source", "/shadow")],
        };
        let before = store.execute(&registry, command.clone()).await.unwrap();
        let handle = store.state.lock().unwrap().sessions[&session.sequence]
            .group
            .as_ref()
            .unwrap()
            .handle_for("/source")
            .unwrap();
        for index in 0..63 {
            registry
                .register(
                    WireMirrorPolicy::new(format!("/foreign-{index}"), "/other"),
                    Default::default(),
                )
                .unwrap();
        }
        assert!(store
            .execute(
                &registry,
                MirrorControl::Apply {
                    session,
                    revision: 2,
                    policies: vec![MirrorPolicySpec::new("/source", "/next")]
                }
            )
            .await
            .is_err());
        assert_eq!(store.execute(&registry, command).await.unwrap(), before);
        // Equal metadata is insufficient: cancellation can fence admission
        // before the worker publishes its terminal state.
        registry.offer("/source", "bin:budget-preserved#v1", &[1]);
        assert_eq!(
            handle.stats().enqueued,
            1,
            "failed replacement must leave the previous policy accepting work"
        );
        store.close();
        registry.close();
        registry.wait_closed().await;
    }
}
