// SPDX-License-Identifier: AGPL-3.0-only
use super::{
    health::observed_cohort, supervisor::check_observed, AppSupervisor, ObservedNode,
    ObservedState, ReconcileAction, ReconcileReport,
};
use crate::manifest::ComponentSpec;
use parrot_remote::{system::ComponentPeer, RemoteActorSystem};
use std::{collections::BTreeMap, sync::Arc};

impl AppSupervisor {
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
        self.require_current()?;
        let manifest = self.desired();
        if !manifest.wiring.is_empty()
            || !manifest.mirrors.is_empty()
            || manifest.config_overlay.is_some()
            || manifest.components.iter().any(|spec| {
                spec.hooks != Default::default()
                    || spec.engine != crate::EngineKind::Parrot
                    || spec.alt_artifact.is_some()
                    || matches!(spec.instances, crate::manifest::InstancePolicy::Ephemeral)
            })
        {
            return Err("remote component deployment supports stock Parrot components without wiring, mirrors, host overlays, alternate artifacts, ephemeral lifetime or explicit application hooks".into());
        }
        if inventory.is_empty() || inventory.len() as u64 > self.limits.max_candidates {
            return Err(
                "remote deployment inventory is empty or exceeds the host candidate limit".into(),
            );
        }
        self.limits
            .check_metadata(inventory)
            .map_err(|e| e.to_string())?;
        let peers: BTreeMap<_, _> = inventory
            .keys()
            .map(|node| {
                remote
                    .component_peer(node)
                    .map(|peer| (node.as_str(), peer))
                    .map_err(|e| e.to_string())
            })
            .collect::<Result<_, _>>()?;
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
        for peer in peers.values() {
            peer.check_connection().map_err(|e| e.to_string())?;
        }
        self.require_current()?;
        Ok(report)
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
