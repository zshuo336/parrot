//! Durable Mirror orchestration for local or direct remote Rust shadows.
//! The Unix owner holds FileStateStore's exclusive lock. Every mutating request
//! is journaled first; losing a waiter never discards uncertain responsibility.
//! This is local cooperative ownership, not distributed leader election.
use super::{AppSupervisor, ObservedState, ReconcileAction, ReconcileReport};
use crate::{AppManifest, ApplicationLimits, EngineKind};
use parrot_remote::mirror_control::{
    MirrorControl, MirrorControlReply, MirrorPolicySpec, MirrorSessionId, MirrorSessionPhase,
    MirrorTarget,
};
use parrot_remote::RemoteActorSystem;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MirrorIntentPhase {
    Allocating,
    Applying,
    Applied,
    Closing,
    PreparingTargets,
    RetiringTargets,
    CapturingLegacyTargets,
    ClosingConfirmed,
}
impl MirrorIntentPhase {
    fn retiring(self) -> bool {
        matches!(
            self,
            Self::Closing
                | Self::RetiringTargets
                | Self::CapturingLegacyTargets
                | Self::ClosingConfirmed
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MirrorIntent {
    pub owner: String,
    pub session: MirrorSessionId,
    /// Hash of the entire desired manifest, not a transport callback ID.
    pub desired: String,
    pub revision: u64,
    pub policies: Vec<MirrorPolicySpec>,
    /// Missing in journals written before target-side retirement was supported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_slots: Option<BTreeMap<String, MirrorSessionId>>,
    pub phase: MirrorIntentPhase,
}
impl MirrorIntent {
    fn installed(&self) -> Result<Vec<MirrorPolicySpec>, String> {
        let mut policies = self.policies.clone();
        if let Some(slots) = &self.target_slots {
            for policy in &mut policies {
                if parrot_remote::mirror::parse_instance_shadow(&policy.shadow_path).is_some() {
                    let slot = slots
                        .get(&policy.shadow_path)
                        .ok_or("missing mirror target responsibility")?;
                    policy.shadow_path =
                        parrot_remote::mirror::session_shadow(&policy.shadow_path, *slot)
                            .map_err(|e| e.to_string())?;
                }
            }
        }
        Ok(policies)
    }
}
pub(super) fn validate_journal(
    entries: &BTreeMap<String, MirrorIntent>,
    limits: &ApplicationLimits,
) -> Result<(), String> {
    if entries.len() > 64 {
        return Err("at most 64 mirror node responsibilities".into());
    }
    limits.check_metadata(entries).map_err(|e| e.to_string())?;
    for (node, entry) in entries {
        limits.check_metadata(node).map_err(|e| e.to_string())?;
        if node.is_empty()
            || node.chars().any(char::is_control)
            || entry.session.sequence == 0
            || entry.revision != 1
            || entry.desired.len() != 64
            || !entry.desired.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("invalid mirror journal identity or revision".into());
        }
        MirrorControl::Allocate {
            owner: entry.owner.clone(),
            session: entry.session,
        }
        .validate()?;
        if let Some(slots) = &entry.target_slots {
            for (selector, slot) in slots {
                if slot.sequence == 0
                    || parrot_remote::mirror::parse_instance_shadow(selector).is_none()
                    || !entry.policies.iter().any(|p| &p.shadow_path == selector)
                {
                    return Err("invalid mirror target responsibility".into());
                }
            }
            if entry.phase == MirrorIntentPhase::Allocating && !slots.is_empty() {
                return Err("unallocated source cannot own target slots".into());
            }
            if matches!(
                entry.phase,
                MirrorIntentPhase::Applied | MirrorIntentPhase::Applying
            ) {
                entry.installed()?;
            }
        } else if matches!(
            entry.phase,
            MirrorIntentPhase::PreparingTargets
                | MirrorIntentPhase::RetiringTargets
                | MirrorIntentPhase::CapturingLegacyTargets
                | MirrorIntentPhase::ClosingConfirmed
        ) {
            return Err("missing target journal".into());
        }
        MirrorControl::Apply {
            session: entry.session,
            revision: entry.revision,
            policies: entry.policies.clone(),
        }
        .validate()?;
    }
    Ok(())
}
fn desired_key(manifest: &AppManifest, limits: &ApplicationLimits) -> Result<String, String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(
            manifest
                .to_toml_with_limits(limits)
                .map_err(|e| e.to_string())?
                .as_bytes()
        )
    ))
}
async fn project(
    manifest: &AppManifest,
    observed: &ObservedState,
    limits: &ApplicationLimits,
    remote: &Arc<RemoteActorSystem>,
) -> Result<BTreeMap<String, Vec<MirrorPolicySpec>>, String> {
    let mut nodes = BTreeMap::<String, Vec<MirrorPolicySpec>>::new();
    let mut instances = BTreeMap::<_, String>::new();
    for mirror in &manifest.mirrors {
        if !observed.links_known {
            return Err("mirror placement needs authenticated live-node observations".into());
        }
        let source = manifest.component(&mirror.source).ok_or("unknown source")?;
        let shadow = manifest.component(&mirror.shadow).ok_or("unknown shadow")?;
        if source.engine != EngineKind::Parrot || shadow.engine != EngineKind::Parrot {
            return Err(
                "remote mirror control currently requires Rust source and shadow nodes".into(),
            );
        }
        if !AppSupervisor::healthy_observation(source, &manifest.version, observed)
            || !AppSupervisor::healthy_observation(shadow, &manifest.version, observed)
        {
            return Err("mirror source or shadow lacks current healthy provenance".into());
        }
        let node = observed
            .component_nodes
            .get(&source.name)
            .ok_or("missing source node")?;
        let shadow_node = observed
            .component_nodes
            .get(&shadow.name)
            .ok_or("missing shadow node")?;
        let sources = source
            .instance_paths_with_limits(limits)
            .map_err(|e| e.to_string())?;
        let shadows = shadow
            .instance_paths_with_limits(limits)
            .map_err(|e| e.to_string())?;
        for (index, source_prefix) in sources.into_iter().enumerate() {
            let spec = MirrorPolicySpec {
                source_prefix,
                shadow_path: {
                    let path = &shadows[if shadows.len() == 1 { 0 } else { index }];
                    if matches!(
                        remote.config.security,
                        parrot_remote::RemoteSecurity::MutualTls { .. }
                    ) {
                        match instances.entry((shadow_node, &shadow.name, path.clone())) {
                            std::collections::btree_map::Entry::Occupied(slot) => {
                                slot.get().clone()
                            }
                            std::collections::btree_map::Entry::Vacant(slot) => {
                                let peer = remote
                                    .component_peer(shadow_node)
                                    .map_err(|e| e.to_string())?;
                                let expected =
                                    shadow.deployment_with_limits(&manifest.version, limits)?;
                                let address = peer
                                    .resolve_instance(expected, path)
                                    .await
                                    .map_err(|e| e.to_string())?;
                                let selector = parrot_remote::mirror::instance_shadow(&address)
                                    .map_err(|e| e.to_string())?;
                                slot.insert(selector).clone()
                            }
                        }
                    } else if shadow_node == node {
                        path.clone()
                    } else {
                        format!("parrot://{shadow_node}{path}")
                    }
                },
                capacity: mirror
                    .capacity
                    .try_into()
                    .map_err(|_| "mirror capacity exceeds wire range")?,
                max_message_bytes: mirror
                    .max_message_bytes
                    .try_into()
                    .map_err(|_| "mirror message budget exceeds wire range")?,
                max_pending_bytes: mirror
                    .max_pending_bytes
                    .try_into()
                    .map_err(|_| "mirror pending budget exceeds wire range")?,
                delivery_timeout_ms: mirror
                    .delivery_timeout_ms
                    .try_into()
                    .map_err(|_| "mirror deadline exceeds wire range")?,
            };
            nodes.entry(node.clone()).or_default().push(spec);
        }
    }
    Ok(nodes)
}

/// Owns the local durable store and executes real remote control requests. Drop
/// does not imply remote retirement: reopen the same directory to resume. Hosts
/// must keep node identities authenticated and drive health invalidation from
/// real link/deployment generation events. No internal polling timer is created.
#[cfg(unix)]
pub struct MirrorSupervisor {
    inner: AppSupervisor,
}
#[cfg(unix)]
impl MirrorSupervisor {
    fn upgrade_store(
        directory: &std::path::Path,
        app: &str,
        limits: ApplicationLimits,
    ) -> Result<(Arc<super::FileStateStore>, super::DesiredStateRecord), String> {
        use super::DesiredStateStore;
        let store = Arc::new(super::FileStateStore::open_for_mirror_upgrade(
            directory, limits,
        )?);
        let state = store
            .latest()?
            .ok_or("mirror upgrade requires existing desired state")?;
        if state.manifest.name != app {
            return Err("mirror upgrade application identity mismatch".into());
        }
        Ok((store, state))
    }
    /// Fence ordinary controllers, then retire the original sessions using their live proofs.
    pub async fn prepare_upgrade(
        directory: &std::path::Path,
        app: &str,
        remote: &Arc<RemoteActorSystem>,
        limits: ApplicationLimits,
    ) -> Result<u64, String> {
        let (store, state) = Self::upgrade_store(directory, app, limits)?;
        store.set_mirror_hold(true)?;
        let mut controller = Self {
            inner: AppSupervisor::with_executor(
                state.manifest,
                store,
                Arc::new(super::SystemClock),
                limits,
                true,
            )?,
        };
        while !controller.responsibilities().is_empty() {
            let before = controller.revision();
            let nodes = controller
                .responsibilities()
                .keys()
                .cloned()
                .collect::<Vec<_>>();
            let mut errors = Vec::new();
            for node in nodes {
                let desired = controller.responsibilities()[&node].desired.clone();
                if let Err(error) = controller.progress(&node, None, &desired, remote).await {
                    controller.inner.require_current()?;
                    errors.push(format!("{node}: {error}"));
                }
            }
            if !errors.is_empty() {
                return Err(errors.join("; "));
            }
            if before == controller.revision() {
                return Err("mirror retirement made no progress".into());
            }
        }
        Ok(controller.revision())
    }
    pub(crate) fn release_upgrade(
        directory: &std::path::Path,
        app: &str,
        revision: u64,
        require_retirement: bool,
        limits: ApplicationLimits,
    ) -> Result<(), String> {
        let (store, state) = Self::upgrade_store(directory, app, limits)?;
        if state.revision != revision {
            return Err("mirror upgrade revision mismatch".into());
        }
        if require_retirement && !state.mirrors.is_empty() {
            return Err("original mirror responsibilities still require retirement".into());
        }
        store.set_mirror_hold(false)
    }
    pub(crate) fn inspect_upgrade(
        directory: &std::path::Path,
        app: &str,
    ) -> Result<serde_json::Value, String> {
        let (store, state) = Self::upgrade_store(directory, app, Default::default())?;
        Ok(
            serde_json::json!({"app":app,"held":store.mirror_hold()?,"revision":state.revision,"responsibilities":state.mirrors}),
        )
    }
    pub fn open(
        directory: impl AsRef<std::path::Path>,
        manifest: AppManifest,
        clock: Arc<dyn super::Clock>,
        limits: ApplicationLimits,
    ) -> Result<Self, String> {
        let store = Arc::new(super::FileStateStore::open(directory, limits)?);
        Ok(Self {
            inner: AppSupervisor::with_executor(manifest, store, clock, limits, true)?,
        })
    }
    pub fn desired(&self) -> &AppManifest {
        self.inner.desired()
    }
    pub fn revision(&self) -> u64 {
        self.inner.revision()
    }
    pub fn responsibilities(&self) -> &BTreeMap<String, MirrorIntent> {
        &self.inner.state.mirrors
    }
    pub fn submit(&mut self, manifest: AppManifest) -> Result<(), String> {
        self.inner.submit(manifest)
    }
    pub fn upgrade_generation(&self, component: &str) -> Option<u64> {
        self.inner.upgrade_generation(component)
    }
    pub fn finish_upgrade(&mut self, component: &str, generation: u64) -> Result<bool, String> {
        self.inner.finish_upgrade(component, generation)
    }
    fn save(&mut self, node: &str, entry: Option<MirrorIntent>) -> Result<(), String> {
        let mut journal = self.inner.state.mirrors.clone();
        if let Some(entry) = entry {
            journal.insert(node.into(), entry);
        } else {
            journal.remove(node);
        }
        self.inner.commit_mirrors(journal)
    }
    fn wait(&self, reason: String) -> ReconcileReport {
        ReconcileReport {
            actions: vec![ReconcileAction::Wait {
                comp: self.desired().name.clone(),
                reason,
            }],
            converged: false,
        }
    }
    /// Execute bounded progress. Component changes are withheld until obsolete
    /// mirror sessions have fully retired. Convergence requires a fresh remote
    /// Active receipt with exact owner, session, revision and policy contents.
    pub async fn reconcile_once(
        &mut self,
        observed: &ObservedState,
        remote: &Arc<RemoteActorSystem>,
    ) -> Result<ReconcileReport, String> {
        self.inner.require_current()?;
        let components = self.inner.reconcile_components(observed);
        let desired = desired_key(self.desired(), &self.inner.limits)?;
        let projection = if components.converged {
            project(self.desired(), observed, &self.inner.limits, remote).await
        } else {
            Ok(BTreeMap::new())
        };
        // A transient component/link observation is not an empty mirror
        // configuration. Preserve an already-applied responsibility for the
        // same desired revision until a complete, authenticated projection is
        // available. A changed desired hash still retires the old session.
        let projection_ready = components.converged && projection.is_ok();
        let transient_observation =
            !projection_ready && (!observed.links_known || !observed.live_nodes.is_empty());
        let wanted = projection.as_ref().cloned().unwrap_or_default();
        let mut ready = true;
        let mut retiring = Vec::new();
        let mut current = Vec::new();
        for (node, entry) in &self.inner.state.mirrors {
            if entry.phase.retiring() || entry.desired != desired {
                retiring.push(node.clone());
            } else if transient_observation {
                // An observation gap keeps the current policy and its ownership intact.
                continue;
            } else if wanted.get(node) != Some(&entry.policies) {
                retiring.push(node.clone());
            } else {
                current.push(node.clone());
            }
        }
        let mut first_error = None;
        for node in retiring {
            ready = false;
            if let Err(error) = self
                .progress(&node, wanted.get(&node), &desired, remote)
                .await
            {
                // Only continue another owner's cleanup while our durable revision
                // is still current, including after an ambiguous store failure.
                self.inner.require_current()?;
                first_error.get_or_insert_with(|| format!("retiring source {node}: {error}"));
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        for node in current {
            ready &= self
                .progress(&node, wanted.get(&node), &desired, remote)
                .await?;
        }
        // Finish all old responsibility before opening a new placement. A lost
        // source link is not proof that its old mirror workers have stopped.
        if self.inner.state.mirrors.iter().any(|(node, entry)| {
            entry.desired != desired
                || wanted.get(node) != Some(&entry.policies)
                || entry.phase.retiring()
        }) {
            return Ok(self.wait("waiting for mirror retirement receipt".into()));
        }
        if !components.converged {
            return Ok(components);
        }
        if let Err(reason) = projection {
            return Ok(self.wait(reason));
        }
        for (node, policies) in &wanted {
            if self.inner.state.mirrors.contains_key(node) {
                continue;
            }
            let reply = remote
                .control_mirror(node, MirrorControl::Candidate)
                .await
                .map_err(|e| e.to_string())?;
            let MirrorControlReply::Candidate { session } = reply else {
                return Err("invalid allocation candidate".into());
            };
            let owner = format!(
                "parrot-app:{:x}",
                Sha256::digest(self.desired().name.as_bytes())
            );
            // This commit precedes the first request capable of creating a session.
            self.save(
                node,
                Some(MirrorIntent {
                    owner,
                    session,
                    desired: desired.clone(),
                    revision: 1,
                    policies: policies.clone(),
                    target_slots: Some(BTreeMap::new()),
                    phase: MirrorIntentPhase::Allocating,
                }),
            )?;
            ready = false;
        }
        if ready && self.inner.state.mirrors.len() == wanted.len() {
            Ok(components)
        } else {
            Ok(self.wait("waiting for current mirror policy receipt".into()))
        }
    }
    async fn progress(
        &mut self,
        node: &str,
        wanted: Option<&Vec<MirrorPolicySpec>>,
        desired: &str,
        remote: &Arc<RemoteActorSystem>,
    ) -> Result<bool, String> {
        let mut entry = self.inner.state.mirrors[node].clone();
        let current = entry.desired == desired && wanted == Some(&entry.policies);
        if entry.phase == MirrorIntentPhase::Allocating {
            let result = remote
                .control_mirror(
                    node,
                    MirrorControl::Allocate {
                        owner: entry.owner.clone(),
                        session: entry.session,
                    },
                )
                .await;
            let reply = match result {
                Ok(reply) => reply,
                Err(error) => {
                    // A competing allocator may have consumed this exact slot.
                    // Only a terminal proof for this slot permits forgetting it.
                    match remote
                        .control_mirror(
                            node,
                            MirrorControl::Status {
                                session: entry.session,
                            },
                        )
                        .await
                    {
                        Ok(MirrorControlReply::Retired { .. }) => {
                            self.save(node, None)?;
                            return Ok(false);
                        }
                        Ok(MirrorControlReply::Session { owner, .. }) if owner != entry.owner => {
                            self.save(node, None)?;
                            return Ok(false);
                        }
                        _ => return Err(error.to_string()),
                    }
                }
            };
            match reply {
                MirrorControlReply::Session {
                    session,
                    owner,
                    revision: 0,
                    phase: MirrorSessionPhase::Empty,
                    policies,
                } if session == entry.session && owner == entry.owner && policies.is_empty() => {
                    // An empty allocation has never published a policy. Old
                    // journals can start target tracking here before Apply.
                    entry.target_slots.get_or_insert_with(BTreeMap::new);
                    entry.phase = if current
                        && entry.policies.iter().any(|p| {
                            parrot_remote::mirror::parse_instance_shadow(&p.shadow_path).is_some()
                        }) {
                        MirrorIntentPhase::PreparingTargets
                    } else if current {
                        MirrorIntentPhase::Applying
                    } else {
                        MirrorIntentPhase::Closing
                    };
                    self.save(node, Some(entry))?;
                    return Ok(false);
                }
                // Persistence failure after an allocation reply can only leave
                // an empty allocation; arbitrary pre-existing state is not ours.
                _ => return Err("allocation receipt does not match empty owned session".into()),
            }
        }
        let legacy_remote = entry.target_slots.is_none()
            && entry
                .policies
                .iter()
                .any(|p| !p.shadow_path.starts_with('/'));
        let migrate = legacy_remote
            && entry
                .policies
                .iter()
                .all(|p| parrot_remote::mirror::parse_instance_shadow(&p.shadow_path).is_some());
        if (!current || migrate) && !entry.phase.retiring() {
            entry.phase = MirrorIntentPhase::Closing;
            self.save(node, Some(entry.clone()))?;
        }
        // Development and in-process projections also publish by path. A
        // worker's retirement alone cannot prove the destination handler ran.
        let untracked_path = entry
            .policies
            .iter()
            .any(|p| parrot_remote::mirror::parse_instance_shadow(&p.shadow_path).is_none());
        if (legacy_remote || untracked_path) && entry.phase == MirrorIntentPhase::Closing {
            let reply = remote
                .control_mirror(
                    node,
                    MirrorControl::ConfirmLegacyAdmissions {
                        session: entry.session,
                        owner: entry.owner.clone(),
                        policies: entry.installed()?,
                    },
                )
                .await
                .map_err(|e| e.to_string())?;
            let MirrorControlReply::LegacyAdmissions { applied, .. } = reply else {
                return Err("missing legacy source admission receipt".into());
            };
            entry.target_slots.get_or_insert_with(BTreeMap::new);
            entry.phase = if legacy_remote
                && applied
                && entry
                    .policies
                    .iter()
                    .any(|p| parrot_remote::mirror::parse_instance_shadow(&p.shadow_path).is_some())
            {
                MirrorIntentPhase::CapturingLegacyTargets
            } else {
                MirrorIntentPhase::ClosingConfirmed
            };
            self.save(node, Some(entry.clone()))?;
            if entry.phase == MirrorIntentPhase::CapturingLegacyTargets {
                return Ok(false);
            }
        }
        if matches!(
            entry.phase,
            MirrorIntentPhase::PreparingTargets | MirrorIntentPhase::CapturingLegacyTargets
        ) {
            for policy in entry.policies.clone() {
                let path = policy.shadow_path;
                let Some(address) = parrot_remote::mirror::parse_instance_shadow(&path) else {
                    continue;
                };
                let target_node = address.node.clone();
                let slots = entry
                    .target_slots
                    .as_mut()
                    .ok_or("missing target journal")?;
                let slot = match slots.get(&path).copied() {
                    Some(slot) => slot,
                    None => {
                        let slot = remote
                            .control_mirror(&target_node, MirrorControl::TargetCandidate)
                            .await
                            .map_err(|e| e.to_string())?
                            .session();
                        slots.insert(path.clone(), slot);
                        self.save(node, Some(entry.clone()))?;
                        slot
                    }
                };
                let target = MirrorTarget {
                    source: node.into(),
                    source_session: entry.session,
                    address,
                };
                let reply = remote
                    .control_mirror(
                        &target_node,
                        MirrorControl::BindTarget {
                            session: slot,
                            target,
                        },
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                if let MirrorControlReply::Retired { .. } = reply {
                    // A competing controller consumed this never-bound slot.
                    entry
                        .target_slots
                        .as_mut()
                        .ok_or("missing target journal")?
                        .remove(&path);
                    self.save(node, Some(entry))?;
                    return Ok(false);
                }
            }
            if entry.phase == MirrorIntentPhase::PreparingTargets {
                entry.phase = MirrorIntentPhase::Applying;
                self.save(node, Some(entry))?;
                return Ok(false);
            }
            entry.phase = MirrorIntentPhase::ClosingConfirmed;
            self.save(node, Some(entry.clone()))?;
        }
        if matches!(
            entry.phase,
            MirrorIntentPhase::Closing | MirrorIntentPhase::ClosingConfirmed
        ) {
            let reply = remote
                .control_mirror(
                    node,
                    MirrorControl::Close {
                        session: entry.session,
                    },
                )
                .await
                .map_err(|e| e.to_string())?;
            if reply
                != (MirrorControlReply::Retired {
                    session: entry.session,
                })
            {
                return Err("invalid mirror retirement receipt".into());
            }
            if entry.target_slots.as_ref().is_none_or(BTreeMap::is_empty) {
                self.save(node, None)?;
                return Ok(false);
            }
            entry.phase = MirrorIntentPhase::RetiringTargets;
            self.save(node, Some(entry.clone()))?;
        }
        if entry.phase == MirrorIntentPhase::RetiringTargets {
            let slots = entry
                .target_slots
                .clone()
                .ok_or("missing retiring target slots")?;
            let mut first_error = None;
            for (path, slot) in slots {
                let address = parrot_remote::mirror::parse_instance_shadow(&path)
                    .ok_or("invalid target instance")?;
                let target = MirrorTarget {
                    source: node.into(),
                    source_session: entry.session,
                    address,
                };
                if let Err(error) = remote
                    .control_mirror(
                        &target.address.node.clone(),
                        MirrorControl::RetireTarget {
                            session: slot,
                            target,
                        },
                    )
                    .await
                {
                    // Keep the missing receipt in the journal and retire independent targets.
                    first_error.get_or_insert_with(|| format!("retiring {path}: {error}"));
                    continue;
                }
                entry
                    .target_slots
                    .as_mut()
                    .expect("validated target journal")
                    .remove(&path);
                if entry
                    .target_slots
                    .as_ref()
                    .is_some_and(|slots| !slots.is_empty())
                {
                    self.save(node, Some(entry.clone()))?;
                }
            }
            if let Some(error) = first_error {
                return Err(error);
            }
            self.save(node, None)?;
            return Ok(false);
        }
        if entry.phase == MirrorIntentPhase::Applying {
            let reply = remote
                .control_mirror(
                    node,
                    MirrorControl::Apply {
                        session: entry.session,
                        revision: entry.revision,
                        policies: entry.installed()?,
                    },
                )
                .await
                .map_err(|e| e.to_string())?;
            if !matches_active(&entry, &reply) {
                return Err("invalid mirror apply receipt".into());
            }
            entry.phase = MirrorIntentPhase::Applied;
            self.save(node, Some(entry))?;
            return Ok(false);
        }
        let reply = remote
            .control_mirror(
                node,
                MirrorControl::Status {
                    session: entry.session,
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        if matches_active(&entry, &reply) {
            let mut active = true;
            if let Some(slots) = &entry.target_slots {
                for (path, slot) in slots {
                    let address = parrot_remote::mirror::parse_instance_shadow(path)
                        .ok_or("invalid target instance")?;
                    let node_id = address.node.clone();
                    let target = MirrorTarget {
                        source: node.into(),
                        source_session: entry.session,
                        address,
                    };
                    let status = remote
                        .control_mirror(
                            &node_id,
                            MirrorControl::InspectTarget {
                                session: *slot,
                                target,
                            },
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                    if !matches!(status, MirrorControlReply::BoundTarget { .. }) {
                        active = false;
                        break;
                    }
                }
            }
            if active {
                return Ok(current);
            }
        }
        // Retired/superseded observations never prove convergence. Persist
        // cleanup before returning, including external policy interference.
        entry.phase = MirrorIntentPhase::Closing;
        self.save(node, Some(entry))?;
        Ok(false)
    }
}
fn matches_active(entry: &MirrorIntent, reply: &MirrorControlReply) -> bool {
    matches!(reply, MirrorControlReply::Session { session, owner, revision, phase: MirrorSessionPhase::Active, policies }
        if *session==entry.session && owner==&entry.owner && *revision==entry.revision && entry.installed().as_ref()==Ok(policies))
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::{DesiredStateRecord, DesiredStateStore, MemStateStore, SystemClock};
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    struct FaultStore {
        memory: MemStateStore,
        fail_on_commit: AtomicUsize,
    }
    impl DesiredStateStore for FaultStore {
        fn latest(&self) -> Result<Option<DesiredStateRecord>, String> {
            self.memory.latest()
        }
        fn commit(&self, expected: Option<u64>, state: &DesiredStateRecord) -> Result<(), String> {
            if self
                .fail_on_commit
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                == Ok(1)
            {
                return Err("injected receipt persistence failure".into());
            }
            self.memory.commit(expected, state)
        }
    }
    struct Empty;
    #[async_trait::async_trait]
    impl parrot_remote::LocalLookup for Empty {
        async fn lookup(&self, _: &str) -> Option<Box<dyn parrot_api::address::ActorRef>> {
            None
        }
    }
    fn manifest() -> AppManifest {
        AppManifest::from_toml("name='receipt-test'\nversion='1.0.0'\n[[components]]\nname='source'\nengine='parrot'\nartifact={Props={factory='test'}}\n[[components]]\nname='shadow'\nengine='parrot'\nartifact={Props={factory='test'}}\n[[mirrors]]\nsource='source'\nshadow='shadow'\n").unwrap()
    }
    #[test]
    fn desired_identity_keeps_legacy_canonical_bytes() {
        let mut manifest = manifest();
        manifest.components[0].config = Some(
            toml::from_str(
                "value=nan\nwhen=2026-11-13T00:00:00Z\nempty={}\n[\"dot.key\"]\ntext='中文'",
            )
            .unwrap(),
        );
        let legacy = toml::to_string(&manifest).unwrap();
        let limits = ApplicationLimits {
            max_source_bytes: legacy.len() as u64,
            ..Default::default()
        };
        assert_eq!(
            desired_key(&manifest, &limits).unwrap(),
            format!("{:x}", Sha256::digest(legacy.as_bytes()))
        );
        assert!(desired_key(
            &manifest,
            &ApplicationLimits {
                max_source_bytes: limits.max_source_bytes - 1,
                ..limits
            }
        )
        .unwrap_err()
        .contains("source bytes budget exceeded"));
    }
    fn controller(store: Arc<FaultStore>) -> MirrorSupervisor {
        MirrorSupervisor {
            inner: AppSupervisor::with_executor(
                manifest(),
                store,
                Arc::new(SystemClock),
                ApplicationLimits::default(),
                true,
            )
            .unwrap(),
        }
    }
    async fn receipt_failure(phase: MirrorIntentPhase) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        let node = RemoteActorSystem::new(
            parrot_remote::RemoteConfig::mem(format!("receipt-node-{id}")),
            Arc::new(Empty),
        )
        .unwrap();
        let client = RemoteActorSystem::new(
            parrot_remote::RemoteConfig::mem(format!("receipt-client-{id}")),
            Arc::new(Empty),
        )
        .unwrap();
        node.start().await.unwrap();
        client.start().await.unwrap();
        client
            .connect(&parrot_remote::NodeAddr::mem(&node.config.node_id))
            .await
            .unwrap();
        let store = Arc::new(FaultStore {
            memory: MemStateStore::default(),
            fail_on_commit: AtomicUsize::new(0),
        });
        let mut c = controller(store.clone());
        let key = desired_key(c.desired(), &c.inner.limits).unwrap();
        let session = client
            .control_mirror(&node.config.node_id, MirrorControl::Candidate)
            .await
            .unwrap()
            .session();
        let policies = vec![MirrorPolicySpec::new("/user/source", "/user/shadow")];
        let entry = MirrorIntent {
            owner: "receipt-owner".into(),
            session,
            desired: key.clone(),
            revision: 1,
            policies: policies.clone(),
            phase: MirrorIntentPhase::Allocating,
            target_slots: None,
        };
        c.save(&node.config.node_id, Some(entry)).unwrap();
        if phase != MirrorIntentPhase::Allocating {
            c.progress(&node.config.node_id, Some(&policies), &key, &client)
                .await
                .unwrap();
        }
        if phase.retiring() {
            c.progress(&node.config.node_id, Some(&policies), &key, &client)
                .await
                .unwrap();
            let mut entry = c.responsibilities()[&node.config.node_id].clone();
            entry.phase = MirrorIntentPhase::Closing;
            c.save(&node.config.node_id, Some(entry)).unwrap();
        }
        // Closing confirms path admissions, then removes the retired session.
        let fail_on = if phase == MirrorIntentPhase::ClosingConfirmed {
            2
        } else {
            1
        };
        store.fail_on_commit.store(fail_on, Ordering::SeqCst);
        let failure = c
            .progress(&node.config.node_id, Some(&policies), &key, &client)
            .await
            .unwrap_err();
        assert!(
            failure.contains("injected receipt persistence failure"),
            "{failure}"
        );
        let reply = client
            .control_mirror(&node.config.node_id, MirrorControl::Status { session })
            .await
            .unwrap();
        match phase {
            MirrorIntentPhase::Allocating => assert!(matches!(
                reply,
                MirrorControlReply::Session {
                    phase: MirrorSessionPhase::Empty,
                    ..
                }
            )),
            MirrorIntentPhase::Applying => assert!(matches!(
                reply,
                MirrorControlReply::Session {
                    phase: MirrorSessionPhase::Active,
                    ..
                }
            )),
            MirrorIntentPhase::Closing => assert!(matches!(reply, MirrorControlReply::Session {
                phase: MirrorSessionPhase::Closing, session: actual, ..
            } if actual == session)),
            MirrorIntentPhase::ClosingConfirmed => {
                assert_eq!(reply, MirrorControlReply::Retired { session })
            }
            _ => unreachable!(),
        }
        // The old durable phase still owns the side effect even though its
        // acknowledgement failed to commit. Recovery retries the same identity.
        assert_eq!(
            store.latest().unwrap().unwrap().mirrors[&node.config.node_id].phase,
            phase
        );
        drop(c);
        let mut c = controller(store.clone());
        c.progress(&node.config.node_id, Some(&policies), &key, &client)
            .await
            .unwrap();
        if phase.retiring() {
            assert!(c.responsibilities().is_empty());
        } else {
            assert_ne!(c.responsibilities()[&node.config.node_id].phase, phase);
        }
        client.shutdown().await.unwrap();
        node.shutdown().await.unwrap();
    }
    #[tokio::test]
    async fn allocation_receipt_storage_failure_keeps_original_slot() {
        receipt_failure(MirrorIntentPhase::Allocating).await;
    }
    #[tokio::test]
    async fn application_receipt_storage_failure_keeps_original_revision() {
        receipt_failure(MirrorIntentPhase::Applying).await;
    }
    #[tokio::test]
    async fn admission_confirmation_storage_failure_keeps_closing_session() {
        receipt_failure(MirrorIntentPhase::Closing).await;
    }
    #[tokio::test]
    async fn retirement_receipt_storage_failure_keeps_cleanup_responsibility() {
        receipt_failure(MirrorIntentPhase::ClosingConfirmed).await;
    }
    #[test]
    fn journal_resource_and_identity_validation_precedes_persistence() {
        let mut entry = MirrorIntent {
            owner: "owner".into(),
            session: MirrorSessionId {
                incarnation: [1; 16],
                sequence: 1,
            },
            desired: "a".repeat(64),
            revision: 1,
            policies: vec![MirrorPolicySpec::new("/source", "/shadow")],
            phase: MirrorIntentPhase::Applied,
            target_slots: None,
        };
        let limits = ApplicationLimits::default();
        assert!(
            validate_journal(&BTreeMap::from([("node".into(), entry.clone())]), &limits).is_ok()
        );
        let tiny = ApplicationLimits {
            max_metadata_bytes: 64,
            ..limits
        };
        assert!(
            validate_journal(&BTreeMap::from([("node".into(), entry.clone())]), &tiny).is_err()
        );
        entry.session.sequence = 0;
        assert!(validate_journal(&BTreeMap::from([("node".into(), entry)]), &limits).is_err());
    }
}
