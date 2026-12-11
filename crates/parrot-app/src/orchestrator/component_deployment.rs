// SPDX-License-Identifier: AGPL-3.0-only
use super::{
    health::observed_cohort, supervisor::check_observed, AppSupervisor, ObservedNode,
    ObservedState, ReconcileAction, ReconcileReport,
};
use crate::manifest::ComponentSpec;
use parrot_remote::admin_v2::WiringPhase;
use parrot_remote::component_instance::{ComponentAddress, ComponentWiring};
use parrot_remote::{system::ComponentPeer, RemoteActorSystem};
use std::{collections::BTreeMap, sync::Arc};

pub(crate) struct StagedComponents {
    pub(crate) generations: BTreeMap<String, [u8; 16]>,
    observed: ObservedState,
}

pub(crate) struct ReleaseRoutes {
    pub supervisor: AppSupervisor,
    pub inventory: BTreeMap<String, ObservedNode>,
    pub attempt: [u8; 16],
    pub generations: BTreeMap<String, [u8; 16]>,
    pub aliases: BTreeMap<String, String>,
}

impl ReleaseRoutes {
    async fn resolve(
        &self,
        remote: &Arc<RemoteActorSystem>,
        active: &AppSupervisor,
        sources: &ObservedState,
    ) -> Result<BTreeMap<String, ComponentAddress>, String> {
        let target = &self.supervisor;
        let observed = target
            .inspect_staged(remote, &self.inventory, self.attempt, &self.generations)
            .await?;
        let peers = target.component_peers(remote, &self.inventory)?;
        let mut resolved = BTreeMap::new();
        let active_aliases: std::collections::BTreeSet<_> =
            active.desired().wiring.iter().map(|w| &w.from).collect();
        for (alias, endpoint) in &self.aliases {
            if !active_aliases.contains(alias) {
                return Err(format!("unknown active release alias {alias}"));
            }
            let (source, _) = crate::manifest::wire_endpoint(alias)?;
            let (name, path) = crate::manifest::wire_endpoint(endpoint)?;
            let spec = target
                .desired()
                .component(name)
                .ok_or_else(|| format!("unknown release target {name}"))?;
            let peer = &peers[observed.component_nodes[name].as_str()];
            let address = peer
                .resolve_wire_target(
                    target.deploy_payload(spec)?,
                    path,
                    &sources.component_nodes[source],
                )
                .await
                .map_err(|e| format!("resolve release target {endpoint}: {e}"))?;
            resolved.insert(alias.clone(), address);
        }
        // A child path can have a separate generation from its owning component.
        target
            .inspect_staged(remote, &self.inventory, self.attempt, &self.generations)
            .await?;
        Ok(resolved)
    }
}

#[async_trait::async_trait]
pub(crate) trait ActivationJournal {
    async fn wiring_permit(
        &self,
        peer: &ComponentPeer,
    ) -> Result<Option<parrot_remote::admin_v2::WiringPermit>, String>;
    fn pending_source(&self, component: &str) -> bool;
    fn ordered(&self) -> bool;
    async fn decide(
        &mut self,
        groups: &BTreeMap<&str, Vec<ComponentWiring>>,
    ) -> Result<[u8; 16], String>;
    fn published(&self, node: &str) -> Result<(), String>;
}

impl AppSupervisor {
    /// Start a candidate in a separate inventory before publishing application
    /// wiring. A failed pass retires only generations created by this call.
    pub async fn stage_remote_components(
        &self,
        remote: &Arc<RemoteActorSystem>,
        inventory: &BTreeMap<String, ObservedNode>,
    ) -> Result<(), String> {
        self.stage_attempt(remote, inventory, None)
            .await
            .map(|_| ())
    }

    pub(crate) async fn stage_attempt(
        &self,
        remote: &Arc<RemoteActorSystem>,
        inventory: &BTreeMap<String, ObservedNode>,
        attempt: Option<([u8; 16], bool)>,
    ) -> Result<StagedComponents, String> {
        self.require_current()?;
        let peers = self.component_peers(remote, inventory)?;
        let mut observed = ObservedState {
            links_known: true,
            live_nodes: inventory.keys().cloned().collect(),
            node_metadata: inventory.clone(),
            ..Default::default()
        };
        let manifest = self.desired();
        let mut prepared = Vec::new();
        for spec in crate::planner::dependency_order(manifest) {
            let node = Self::node_for(spec, &observed)
                .ok_or_else(|| format!("no candidate placement for {}", spec.name))?;
            let selector = format!("/user/{}", spec.name);
            for (&other, peer) in &peers {
                if other != node && !observed_cohort(peer.status(&selector).await)?.is_empty() {
                    return Err(format!("{} already present on {other}", spec.name));
                }
            }
            observed
                .component_nodes
                .insert(spec.name.clone(), node.clone());
            prepared.push((spec, node, selector, self.deploy_payload(spec)?));
        }
        let mut created = Vec::new();
        let mut uncertain_creation = false;
        let outcome: Result<(), String> = async {
            for (spec, node, selector, command) in prepared {
                self.require_current()?;
                let peer = &peers[node.as_str()];
                let receipt = peer
                    .stage_with_attempt(command, attempt)
                    .await
                    .map_err(|e| {
                        use parrot_remote::admin_v2::v2_err;
                        // Connection loss can also reach us as a synthesized
                        // AdminRejected when the pending RPC table closes.
                        uncertain_creation = !matches!(
                            e,
                            parrot_remote::RemoteError::AdminRejected {
                                code: v2_err::ARTIFACT_FETCH
                                    | v2_err::ARTIFACT_DIGEST
                                    | v2_err::DIALECT_MISMATCH
                                    | v2_err::FACTORY_NOT_FOUND
                                    | v2_err::SPAWN_FAILED
                                    | v2_err::COMPONENT_CHANGED,
                                ..
                            }
                        );
                        format!("stage {} on {node}: {e}", spec.name)
                    })?;
                created.push((spec, node.clone(), receipt));
                let states = observed_cohort(peer.status(&selector).await)?;
                observed.components.insert(spec.name.clone(), states);
                check_observed(&observed, &self.limits)?;
                if !Self::healthy_observation(spec, &manifest.version, &observed) {
                    return Err(format!("candidate {} unhealthy on {node}", spec.name));
                }
            }
            for (spec, _, receipt) in &created {
                receipt
                    .confirm(self.deploy_payload(spec)?)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            for peer in peers.values() {
                peer.check_connection().map_err(|e| e.to_string())?;
            }
            self.require_current()
        }
        .await;
        if let Err(error) = outcome {
            if matches!(attempt, Some((_, true))) {
                return Err(error);
            }
            if attempt.is_some() && uncertain_creation {
                return Err(format!(
                    "{error}; creation outcome unknown; retry with the same candidate journal"
                ));
            }
            for (spec, node, receipt) in created.into_iter().rev() {
                receipt
                    .retire(std::time::Duration::from_secs(5))
                    .await
                    .map_err(|e| {
                        format!(
                            "{error}; candidate rollback incomplete at {} on {node}: {e}",
                            spec.name
                        )
                    })?;
            }
            return Err(error);
        }
        let generations = created
            .into_iter()
            .map(|(spec, _, receipt)| (spec.name.clone(), receipt.generation()))
            .collect();
        Ok(StagedComponents {
            generations,
            observed,
        })
    }

    /// Install the manifest's aliases on exactly the confirmed candidate. The
    /// inspect-only stage requests never (re)create a component. Alias updates
    /// are checked across sources and published atomically per node. Retry the
    /// same publication if a node becomes unavailable during the commit pass.
    pub async fn activate_staged_components(
        &self,
        remote: &Arc<RemoteActorSystem>,
        inventory: &BTreeMap<String, ObservedNode>,
        attempt: [u8; 16],
        generations: &BTreeMap<String, [u8; 16]>,
    ) -> Result<BTreeMap<String, ComponentAddress>, String> {
        self.activate_with_journal(remote, inventory, attempt, generations, None, None)
            .await
    }

    async fn inspect_staged(
        &self,
        remote: &Arc<RemoteActorSystem>,
        inventory: &BTreeMap<String, ObservedNode>,
        attempt: [u8; 16],
        generations: &BTreeMap<String, [u8; 16]>,
    ) -> Result<ObservedState, String> {
        let staged = self
            .stage_attempt(remote, inventory, Some((attempt, true)))
            .await?;
        if &staged.generations != generations {
            return Err("confirmed candidate generations have changed".into());
        }
        Ok(staged.observed)
    }

    pub(crate) async fn activate_with_journal(
        &self,
        remote: &Arc<RemoteActorSystem>,
        inventory: &BTreeMap<String, ObservedNode>,
        attempt: [u8; 16],
        generations: &BTreeMap<String, [u8; 16]>,
        journal: Option<&mut (dyn ActivationJournal + Send + Sync)>,
        release: Option<&ReleaseRoutes>,
    ) -> Result<BTreeMap<String, ComponentAddress>, String> {
        let inspect = || self.inspect_staged(remote, inventory, attempt, generations);
        let observed = inspect().await?;
        let peers = self.component_peers(remote, inventory)?;
        let overrides = match release {
            Some(release) => release.resolve(remote, self, &observed).await?,
            None => BTreeMap::new(),
        };
        let addresses = Box::pin(self.reconcile_wiring(
            &peers,
            &observed,
            Some(generations),
            journal,
            &overrides,
        ))
        .await?;
        inspect().await?;
        if let Some(release) = release {
            if release.resolve(remote, self, &observed).await? != overrides {
                return Err("release targets changed during activation".into());
            }
        }
        for peer in peers.values() {
            peer.check_connection().map_err(|e| e.to_string())?;
        }
        Ok(addresses)
    }

    /// Run one deployment pass using a complete, operator-owned node inventory.
    /// All nodes must be direct mTLS peers. Use one controller for the inventory
    /// and reserve component names across its nodes. Retry uncertain operations
    /// with the same desired state: Node compares the complete deployment.
    ///
    /// Deploy actions have received their path receipts. A later pass confirms
    /// running state. Convergence covers named desired components only. This
    /// additive pass cannot discover removed names or retire an old generation.
    pub async fn reconcile_remote_components(
        &mut self,
        remote: &Arc<RemoteActorSystem>,
        inventory: &BTreeMap<String, ObservedNode>,
    ) -> Result<ReconcileReport, String> {
        self.reconcile_remote_with_wiring(remote, inventory)
            .await
            .map(|(report, _)| report)
    }

    /// Return the addresses issued by the source nodes, keyed by manifest alias.
    pub async fn reconcile_remote_with_wiring(
        &mut self,
        remote: &Arc<RemoteActorSystem>,
        inventory: &BTreeMap<String, ObservedNode>,
    ) -> Result<(ReconcileReport, BTreeMap<String, ComponentAddress>), String> {
        self.require_current()?;
        let peers = self.component_peers(remote, inventory)?;
        let manifest = self.desired();
        let mut observed = ObservedState {
            links_known: true,
            live_nodes: inventory.keys().cloned().collect(),
            node_metadata: inventory.clone(),
            ..Default::default()
        };
        for spec in &manifest.components {
            let selector = format!("/user/{}", spec.name);
            let mut owner = None;
            for (&node, peer) in &peers {
                let states = observed_cohort(peer.status(&selector).await)
                    .map_err(|e| format!("observe {} on {node}: {e}", spec.name))?;
                if !states.is_empty() {
                    if owner.is_some() {
                        return Err(format!(
                            "{} has instances on multiple inventory nodes",
                            spec.name
                        ));
                    }
                    owner = Some(node.to_owned());
                    observed.components.insert(spec.name.clone(), states);
                }
            }
            if let Some(node) = owner.or_else(|| Self::node_for(spec, &observed)) {
                observed.component_nodes.insert(spec.name.clone(), node);
                observed.components.entry(spec.name.clone()).or_default();
            }
            check_observed(&observed, &self.limits)?;
        }
        for peer in peers.values() {
            peer.check_connection().map_err(|e| e.to_string())?;
        }
        // Status has version and paths, but no artifact or configuration digest.
        // Confirm already-running dependencies against Node's idempotency check.
        for spec in &manifest.components {
            if self.upgrade_in_flight(&spec.name).is_none()
                && Self::healthy_observation(spec, &manifest.version, &observed)
            {
                let node = &observed.component_nodes[&spec.name];
                let peer = &peers[node.as_str()];
                self.ensure_remote(peer, spec).await?;
                // An instance can disappear between observation and idempotent
                // deploy. Only a fresh status receipt can release dependencies.
                let states = peer
                    .status(&format!("/user/{}", spec.name))
                    .await
                    .map_err(|e| e.to_string())?;
                observed.components.insert(spec.name.clone(), states);
                check_observed(&observed, &self.limits)?;
                if !Self::healthy_observation(spec, &manifest.version, &observed) {
                    return Err(format!(
                        "{} changed during deployment verification",
                        spec.name
                    ));
                }
            }
        }
        let mut report = self.reconcile_once(&observed);
        let mut actions = Vec::new();
        for action in report.actions {
            match &action {
                ReconcileAction::Drain { comp } => actions.push(ReconcileAction::Wait {
                    comp: comp.clone(),
                    reason: "existing cohort requires retirement before replacement".into(),
                }),
                ReconcileAction::Stop { .. } => (),
                ReconcileAction::Deploy { comp, node } => {
                    if observed.components.get(comp).is_some_and(Vec::is_empty) {
                        self.ensure_remote(
                            &peers[node.as_str()],
                            manifest.component(comp).expect("desired deployment action"),
                        )
                        .await?;
                        actions.push(action);
                    }
                }
                ReconcileAction::Wait { .. } => actions.push(action),
            }
        }
        report.actions = actions;
        let addresses = if report.converged {
            Box::pin(self.reconcile_wiring(&peers, &observed, None, None, &BTreeMap::new())).await?
        } else {
            BTreeMap::new()
        };
        for peer in peers.values() {
            peer.check_connection().map_err(|e| e.to_string())?;
        }
        self.require_current()?;
        Ok((report, addresses))
    }

    async fn reconcile_wiring(
        &self,
        peers: &BTreeMap<&str, ComponentPeer>,
        observed: &ObservedState,
        generations: Option<&BTreeMap<String, [u8; 16]>>,
        journal: Option<&mut (dyn ActivationJournal + Send + Sync)>,
        overrides: &BTreeMap<String, ComponentAddress>,
    ) -> Result<BTreeMap<String, ComponentAddress>, String> {
        let prepared = Box::pin(self.prepare_wiring(
            peers,
            observed,
            generations,
            journal.as_deref(),
            overrides,
        ))
        .await?;
        let barrier = prepared.len() > 1
            || !overrides.is_empty()
            || journal.as_ref().is_some_and(|j| j.ordered());
        Box::pin(self.publish_wiring(peers, prepared, journal, barrier)).await
    }

    async fn prepare_wiring<'a>(
        &self,
        peers: &BTreeMap<&str, ComponentPeer>,
        observed: &'a ObservedState,
        generations: Option<&BTreeMap<String, [u8; 16]>>,
        journal: Option<&(dyn ActivationJournal + Send + Sync)>,
        overrides: &BTreeMap<String, ComponentAddress>,
    ) -> Result<BTreeMap<&'a str, Vec<ComponentWiring>>, String> {
        let manifest = self.desired();
        let mut grouped = BTreeMap::<&str, BTreeMap<String, ComponentAddress>>::new();
        for wire in &manifest.wiring {
            let (name, alias) = crate::manifest::wire_endpoint(&wire.from)?;
            if let Some(address) = overrides.get(&wire.from) {
                grouped
                    .entry(name)
                    .or_default()
                    .insert(alias.into(), address.clone());
                continue;
            }
            let (target, path) = crate::manifest::wire_endpoint(&wire.to)?;
            let spec = manifest.component(target).ok_or("missing wire target")?;
            let peer = &peers[observed.component_nodes[target].as_str()];
            let address = peer
                .resolve_wire_target(
                    self.deploy_payload(spec)?,
                    path,
                    &observed.component_nodes[name],
                )
                .await
                .map_err(|e| format!("resolve {}: {e}", wire.to))?;
            grouped
                .entry(name)
                .or_default()
                .insert(alias.into(), address);
        }
        let mut prepared = BTreeMap::<&str, Vec<ComponentWiring>>::new();
        for spec in &manifest.components {
            let node = observed.component_nodes[&spec.name].as_str();
            let peer = &peers[node];
            let aliases = grouped.remove(spec.name.as_str()).unwrap_or_default();
            if aliases.is_empty() {
                let selector = format!("/_wiring/managed/{}", spec.name);
                let states = observed_cohort(peer.status(&selector).await)?;
                if states.is_empty()
                    && !journal
                        .as_ref()
                        .is_some_and(|j| j.pending_source(&spec.name))
                {
                    continue;
                }
                if !states.is_empty()
                    && !matches!(states.as_slice(), [s] if s.path == selector && s.state == "managed" && s.version == manifest.version)
                {
                    return Err(format!(
                        "unexpected managed wiring status for {}",
                        spec.name
                    ));
                }
            }
            let source = peer
                .resolve_wiring_source(self.deploy_payload(spec)?)
                .await
                .map_err(|e| format!("resolve source {}: {e}", spec.name))?;
            prepared
                .entry(node)
                .or_default()
                .push(ComponentWiring { source, aliases });
        }
        if let Some(generations) = generations {
            // Address resolution ran after the stage check. A descendant has
            // its own generation; bracket resolution with deployment receipts.
            for spec in &manifest.components {
                let peer = &peers[observed.component_nodes[&spec.name].as_str()];
                let current = peer
                    .prepare_retirement(self.deploy_payload(spec)?)
                    .await
                    .map_err(|e| format!("verify {} before activation: {e}", spec.name))?;
                if !current.is_some_and(|r| generations.get(&spec.name) == Some(&r.generation())) {
                    return Err(format!("{} changed during candidate activation", spec.name));
                }
            }
        }
        Ok(prepared)
    }

    async fn publish_wiring(
        &self,
        peers: &BTreeMap<&str, ComponentPeer>,
        prepared: BTreeMap<&str, Vec<ComponentWiring>>,
        journal: Option<&mut (dyn ActivationJournal + Send + Sync)>,
        barrier: bool,
    ) -> Result<BTreeMap<String, ComponentAddress>, String> {
        let mut addresses = BTreeMap::new();
        if barrier {
            for (node, sources) in &prepared {
                self.require_current()?;
                if let Some(journal) = journal.as_ref() {
                    peers[node]
                        .activate_node_wiring_with_permit(
                            sources,
                            [0; 16],
                            WiringPhase::Check,
                            journal.wiring_permit(&peers[node]).await?,
                        )
                        .await
                } else {
                    peers[node].reconcile_node_wiring(sources, true).await
                }
                .map_err(|e| format!("check wiring on {node}: {e}"))?;
            }
        }
        if let Some(journal) = journal.filter(|_| barrier) {
            let decision = journal.decide(&prepared).await?;
            for (node, sources) in &prepared {
                self.require_current()?;
                peers[node]
                    .activate_node_wiring_with_permit(
                        sources,
                        decision,
                        WiringPhase::Hold,
                        journal.wiring_permit(&peers[node]).await?,
                    )
                    .await
                    .map_err(|e| format!("hold {node} for activation: {e}"))?;
            }
            for (node, sources) in &prepared {
                self.require_current()?;
                addresses.extend(
                    peers[node]
                        .activate_node_wiring_with_permit(
                            sources,
                            decision,
                            WiringPhase::Publish,
                            journal.wiring_permit(&peers[node]).await?,
                        )
                        .await
                        .map_err(|e| format!("publish {node} for activation: {e}"))?,
                );
                journal.published(node)?;
            }
            // Earlier participants may have accepted a successor while later nodes published.
            for (node, sources) in &prepared {
                self.require_current()?;
                let current = peers[node]
                    .activate_node_wiring_with_permit(
                        sources,
                        decision,
                        WiringPhase::Publish,
                        journal.wiring_permit(&peers[node]).await?,
                    )
                    .await
                    .map_err(|e| format!("confirm activation on {node}: {e}"))?;
                if current
                    .iter()
                    .any(|(alias, addr)| addresses.get(alias) != Some(addr))
                {
                    return Err(format!("published wiring changed on {node}"));
                }
            }
            return Ok(addresses);
        }
        for (node, mut sources) in prepared {
            self.require_current()?;
            let peer = &peers[node];
            if sources.len() == 1 {
                let wiring = sources.pop().expect("one source");
                let name = wiring.source.component.clone();
                let bindings = peer
                    .reconcile_wiring(wiring)
                    .await
                    .map_err(|e| format!("wire {name}: {e}"))?;
                addresses.extend(
                    bindings
                        .into_iter()
                        .map(|(alias, addr)| (format!("{name}:{alias}"), addr)),
                );
            } else {
                addresses.extend(
                    peer.reconcile_node_wiring(&sources, false)
                        .await
                        .map_err(|e| format!("publish wiring on {node}: {e}"))?,
                );
            }
        }
        Ok(addresses)
    }

    /// Explicitly retire matching components in reverse dependency order.
    /// Preflight checks all inventory nodes before the first mutation. Partial
    /// failure leaves unretired dependencies running. A subsequent invocation
    /// targets the then-current generations matching the supplied manifest.
    pub async fn retire_remote_components(
        &mut self,
        remote: &Arc<RemoteActorSystem>,
        inventory: &BTreeMap<String, ObservedNode>,
        timeout: std::time::Duration,
    ) -> Result<Vec<(String, String, u32)>, String> {
        self.retire_generations(remote, inventory, timeout, None)
            .await
    }

    pub(crate) async fn retire_generations(
        &self,
        remote: &Arc<RemoteActorSystem>,
        inventory: &BTreeMap<String, ObservedNode>,
        timeout: std::time::Duration,
        generations: Option<&BTreeMap<String, [u8; 16]>>,
    ) -> Result<Vec<(String, String, u32)>, String> {
        self.require_current()?;
        let components = &self.desired().components;
        if generations.is_some_and(|g| {
            g.len() != components.len() || components.iter().any(|spec| !g.contains_key(&spec.name))
        }) {
            return Err("candidate journal component set differs from manifest".into());
        }
        let peers = self.component_peers(remote, inventory)?;
        let mut prepared = Vec::new();
        for spec in crate::planner::dependency_order(self.desired())
            .into_iter()
            .rev()
        {
            let mut selected = None;
            for (&node, peer) in &peers {
                let receipt = peer
                    .prepare_retirement(self.deploy_payload(spec)?)
                    .await
                    .map_err(|e| format!("inspect {} on {node}: {e}", spec.name))?;
                if let Some(receipt) = receipt {
                    let held = format!("/_wiring/held/{}", spec.name);
                    if !observed_cohort(peer.status(&held).await)?.is_empty() {
                        return Err(format!(
                            "{} on {node}: wiring is held for activation",
                            spec.name
                        ));
                    }
                    if generations.is_some_and(|g| g[&spec.name] != receipt.generation()) {
                        return Err(format!(
                            "{} on {node} has changed generation since staging",
                            spec.name
                        ));
                    }
                    if selected.is_some() {
                        return Err(format!(
                            "{} has instances on multiple inventory nodes",
                            spec.name
                        ));
                    }
                    selected = Some((spec, node, receipt));
                }
            }
            prepared.extend(selected);
        }
        if components.len() > 1
            || components
                .iter()
                .any(|spec| spec.instances.instance_count() > 1)
        {
            use parrot_remote::admin_v2::ForwardingBarrier::{Seal, SealRoots, Wait, WaitRoots};
            for phase in [Seal, Wait, SealRoots, WaitRoots] {
                for (spec, node, receipt) in &prepared {
                    self.require_current()?;
                    receipt
                        .forwarding_barrier(phase, timeout)
                        .await
                        .map_err(|e| {
                            format!("retirement {phase:?} for {} on {node}: {e}", spec.name)
                        })?;
                }
            }
        }
        let mut retired = Vec::new();
        for (spec, node, receipt) in prepared {
            self.require_current()?;
            for peer in peers.values() {
                peer.check_connection().map_err(|e| e.to_string())?;
            }
            let count = receipt
                .retire(timeout)
                .await
                .map_err(|e| format!("retire {} on {node}: {e}", spec.name))?;
            if peers[node]
                .prepare_retirement(self.deploy_payload(spec)?)
                .await
                .map_err(|e| e.to_string())?
                .is_some()
            {
                return Err(format!(
                    "{} still present after retirement on {node}",
                    spec.name
                ));
            }
            retired.push((spec.name.clone(), node.to_owned(), count));
        }
        if generations.is_some() {
            for spec in components {
                for (&node, peer) in &peers {
                    if peer
                        .prepare_retirement(self.deploy_payload(spec)?)
                        .await
                        .map_err(|e| format!("verify {} on {node}: {e}", spec.name))?
                        .is_some()
                    {
                        return Err(format!(
                            "{} present during final retirement check on {node}",
                            spec.name
                        ));
                    }
                }
            }
        }
        for peer in peers.values() {
            peer.check_connection().map_err(|e| e.to_string())?;
        }
        self.require_current()?;
        Ok(retired)
    }

    fn component_peers<'a>(
        &self,
        remote: &Arc<RemoteActorSystem>,
        inventory: &'a BTreeMap<String, ObservedNode>,
    ) -> Result<BTreeMap<&'a str, ComponentPeer>, String> {
        let manifest = self.desired();
        for wire in &manifest.wiring {
            if wire.qos == "wan" {
                return Err(format!("{} requires direct LAN delivery", wire.from));
            }
        }
        if !manifest.mirrors.is_empty()
            || manifest.config_overlay.is_some()
            || manifest.components.iter().any(|spec| {
                spec.hooks != Default::default()
                    || spec.engine != crate::EngineKind::Parrot
                    || spec.alt_artifact.is_some()
                    || matches!(spec.instances, crate::manifest::InstancePolicy::Ephemeral)
            })
        {
            return Err("remote component deployment supports stock Parrot components without mirrors, host overlays, alternate artifacts, ephemeral lifetime or explicit application hooks".into());
        }
        if inventory.is_empty() || inventory.len() as u64 > self.limits.max_candidates {
            return Err(
                "remote deployment inventory is empty or exceeds the host candidate limit".into(),
            );
        }
        self.limits
            .check_metadata(inventory)
            .map_err(|e| e.to_string())?;
        inventory
            .keys()
            .map(|node| {
                remote
                    .component_peer(node)
                    .map(|peer| (node.as_str(), peer))
                    .map_err(|e| e.to_string())
            })
            .collect()
    }

    async fn ensure_remote(
        &self,
        peer: &ComponentPeer,
        spec: &ComponentSpec,
    ) -> Result<(), String> {
        self.require_current()?;
        let expected = spec
            .instance_paths_with_limits(&self.limits)
            .map_err(|e| e.to_string())?;
        let paths = peer
            .deploy(self.deploy_payload(spec)?)
            .await
            .map_err(|e| e.to_string())?;
        if paths != expected {
            return Err(format!(
                "{} returned unexpected instance paths: {paths:?}",
                spec.name
            ));
        }
        Ok(())
    }
}
