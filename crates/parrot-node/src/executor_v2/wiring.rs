// SPDX-License-Identifier: AGPL-3.0-only
use super::{failed_v2, v2_err, NodeComponentExecutor, NODE_OWNER, R};
use parrot_remote::admin_v2::WiringPermit;
use parrot_remote::component_instance::{
    ComponentAddress, ComponentInstance, ComponentWire, ComponentWiring, WireTarget,
};
use std::collections::{BTreeMap, BTreeSet};

type Addresses = BTreeMap<String, ComponentAddress>;

#[derive(Clone, Copy)]
enum Publication {
    Validate,
    Apply,
    Hold(u64, [u8; 32]),
    Publish(u64, [u8; 32]),
}

#[derive(Default)]
pub(super) struct WiringBarrier {
    epoch: u64,
    sequence: u64,
    digest: Option<[u8; 32]>,
    pub(super) held: bool,
}

struct PreparedAlias<'a> {
    alias: &'a str,
    path: String,
    target: &'a ComponentAddress,
    instance: Option<ComponentInstance>,
}

struct WireUpdate {
    bindings: BTreeMap<String, Binding>,
    addresses: Addresses,
    replacing: usize,
}

impl WireUpdate {
    fn preserves_bindings(&self, entry: &super::Deployment) -> bool {
        self.bindings.len() == self.replacing
            && self.bindings.iter().all(|(path, binding)| {
                entry
                    .wires
                    .get(path)
                    .is_some_and(|old| old.id == binding.id)
            })
    }
}

pub(super) struct Binding {
    pub(super) managed: bool,
    id: uuid::Uuid,
    // A concrete SDK binding has one owner. A component alias rotates among
    // surviving members; each call uses the selected member's drain barrier.
    source_member: Option<String>,
    next_member: usize,
    target: ComponentAddress,
    // A local target is resolved by generation on each call, under the owner lock.
    remote: Option<ComponentInstance>,
}

fn local_instance(
    engine: &super::ThreadActorSystem,
    records: &BTreeMap<String, super::Deployment>,
    target: &ComponentAddress,
) -> Option<parrot_api::types::BoxedActorRef> {
    let entry = records.get(&target.component)?;
    let (id, actor) = entry.target(engine, &target.path)?;
    (id.as_bytes() == &target.generation).then_some(actor)
}

impl NodeComponentExecutor {
    pub(crate) async fn node_wire(
        component: &str,
        binding: [u8; 16],
        path: &str,
    ) -> Option<WireTarget> {
        let owner = NODE_OWNER.get()?;
        let (start, attempts, selected_binding) = {
            let mut records = owner.records.lock().unwrap();
            let entry = records.get_mut(component)?;
            let wire = entry.wires.get_mut(path)?;
            if wire.managed && entry.wiring_barrier.held {
                return None;
            }
            let count = entry.instances.len();
            let through_entry = wire.managed && entry.generation.as_bytes() == &binding;
            if !entry.committed || (!through_entry && wire.id.as_bytes() != &binding) || count == 0
            {
                return None;
            }
            if wire.source_member.is_some() {
                (0, 1, wire.id)
            } else {
                let first = wire.next_member % count;
                wire.next_member = (first + 1) % count;
                (first, count, wire.id)
            }
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        for offset in 0..attempts {
            let source = {
                let records = owner.records.lock().unwrap();
                let entry = records.get(component)?;
                let wire = entry.wires.get(path).filter(|b| b.id == selected_binding)?;
                // Removals can shift the index of a pinned SDK member.
                let instance = if let Some(member) = &wire.source_member {
                    entry.instances.iter().find(|i| i.path == *member)?
                } else {
                    entry
                        .instances
                        .get((start + offset).checked_rem(entry.instances.len())?)?
                };
                if !instance.admits_business() {
                    continue;
                }
                instance.clone()
            };
            if !tokio::time::timeout_at(deadline, super::instance_alive(&source, None))
                .await
                .ok()?
            {
                continue;
            }
            // No business retry. Recheck the exact binding and member after its
            // async liveness probe, before returning the target to ingress.
            let records = owner.records.lock().unwrap();
            let entry = records.get(component)?;
            let wire = entry.wires.get(path).filter(|b| b.id == selected_binding)?;
            if wire.managed && entry.wiring_barrier.held {
                return None;
            }
            if !source.admits_business() {
                continue;
            }
            let drain = source.actor.forwarding.clone();
            return Some(match &wire.remote {
                Some(target) => WireTarget::Remote(target.clone().with_source_drain(drain)),
                None => WireTarget::Local {
                    actor: local_instance(&crate::NODE.get()?.ts, &records, &wire.target)?,
                    source: drain,
                },
            });
        }
        None
    }

    pub(super) fn install_wire(&self, req_id: u64, wire: &ComponentWire) -> R {
        let wiring = ComponentWiring {
            source: wire.source.clone(),
            aliases: BTreeMap::from([(wire.alias.clone(), wire.target.clone())]),
        };
        match self.update_wires(
            std::slice::from_ref(&wiring),
            false,
            Publication::Apply,
            None,
        ) {
            Ok(mut addresses) => R::WireBound {
                req_id,
                address: addresses
                    .get_mut(&wire.source.component)
                    .unwrap()
                    .remove(&wire.alias)
                    .expect("single wire receipt"),
            },
            Err(detail) => failed_v2(req_id, v2_err::COMPONENT_CHANGED, detail),
        }
    }

    pub(super) fn replace_manifest_wires(&self, req_id: u64, wiring: &ComponentWiring) -> R {
        match self.update_wires(std::slice::from_ref(wiring), true, Publication::Apply, None) {
            Ok(mut groups) => R::WiringReconciled {
                req_id,
                addresses: groups.remove(&wiring.source.component).unwrap(),
            },
            Err(detail) => failed_v2(req_id, v2_err::COMPONENT_CHANGED, detail),
        }
    }

    pub(super) fn replace_node_wires(
        &self,
        req_id: u64,
        sources: &[ComponentWiring],
        validate_only: bool,
    ) -> R {
        self.group_reply(
            req_id,
            sources,
            if validate_only {
                Publication::Validate
            } else {
                Publication::Apply
            },
            None,
        )
    }

    pub(super) fn activate_wires(
        &self,
        req_id: u64,
        sources: &[ComponentWiring],
        decision: [u8; 16],
        phase: parrot_remote::admin_v2::WiringPhase,
        permit: Option<WiringPermit>,
    ) -> R {
        use parrot_remote::admin_v2::WiringPhase;
        use sha2::{Digest, Sha256};
        if phase == WiringPhase::Check {
            return self.group_reply(req_id, sources, Publication::Validate, permit);
        }
        let mut hash = Sha256::new();
        hash.update(decision);
        if serde_json::to_writer(&mut hash, sources).is_err() {
            return failed_v2(
                req_id,
                v2_err::COMPONENT_CHANGED,
                "invalid activation sources",
            );
        }
        let token = hash.finalize().into();
        let sequence = u64::from_be_bytes(decision[..8].try_into().expect("decision prefix"));
        if sequence == 0 {
            return failed_v2(
                req_id,
                v2_err::COMPONENT_CHANGED,
                "invalid activation sequence",
            );
        }
        self.group_reply(
            req_id,
            sources,
            if phase == WiringPhase::Publish {
                Publication::Publish(sequence, token)
            } else {
                Publication::Hold(sequence, token)
            },
            permit,
        )
    }

    fn group_reply(
        &self,
        req_id: u64,
        sources: &[ComponentWiring],
        action: Publication,
        permit: Option<WiringPermit>,
    ) -> R {
        match self.update_wires(sources, true, action, permit) {
            Ok(groups) => R::WiringReconciled {
                req_id,
                addresses: groups
                    .into_iter()
                    .flat_map(|(component, aliases)| {
                        aliases
                            .into_iter()
                            .map(move |(alias, address)| (format!("{component}:{alias}"), address))
                    })
                    .collect(),
            },
            Err(detail) => failed_v2(req_id, v2_err::COMPONENT_CHANGED, detail),
        }
    }

    fn update_wires(
        &self,
        sources: &[ComponentWiring],
        managed: bool,
        action: Publication,
        permit: Option<WiringPermit>,
    ) -> Result<BTreeMap<String, Addresses>, &'static str> {
        let mut names = BTreeSet::new();
        let mut total = 0;
        if sources.is_empty() || sources.len() > super::MAX_OWNED_INSTANCES {
            return Err("invalid wiring source count");
        }
        let mut prepared = Vec::with_capacity(sources.len());
        for wiring in sources {
            if !names.insert(&wiring.source.component) {
                return Err("duplicate wiring source component");
            }
            if wiring.aliases.len() > super::MAX_OWNED_INSTANCES - total {
                return Err("component wire limit reached");
            }
            total += wiring.aliases.len();
            prepared.push((&wiring.source, self.prepare_aliases(wiring)?));
        }
        let mut records = self.owner.records.lock().unwrap();
        let fence = permit.map(|permit| permit.fence);
        let mut remaining: usize = records.values().map(|r| r.wires.len()).sum();
        let mut updates = Vec::with_capacity(sources.len());
        for (source, aliases) in prepared {
            let update = self.plan_bindings(&records, source, aliases, managed)?;
            let entry = &records[&source.component];
            let barrier = &entry.wiring_barrier;
            if let Some(fence) = fence {
                if Some(fence.attempt) != entry.attempt || fence.epoch == 0 {
                    return Err("invalid release attempt or controller epoch");
                }
                if fence.epoch < barrier.epoch {
                    return Err("stale release controller epoch");
                }
                if matches!(action, Publication::Publish(..)) && fence.epoch != barrier.epoch {
                    return Err("controller must hold wiring before publishing");
                }
            } else if barrier.epoch != 0
                && matches!(action, Publication::Hold(..) | Publication::Publish(..))
            {
                return Err("elected wiring requires a controller epoch");
            }
            match action {
                Publication::Publish(sequence, token)
                    if sequence != barrier.sequence || barrier.digest != Some(token) =>
                {
                    return Err("activation does not own the wiring barrier")
                }
                Publication::Hold(sequence, token)
                    if sequence < barrier.sequence
                        || (sequence == barrier.sequence && barrier.digest != Some(token)) =>
                {
                    return Err("stale activation decision")
                }
                Publication::Hold(sequence, _) if barrier.held && sequence != barrier.sequence => {
                    return Err("wiring is held by a different activation")
                }
                Publication::Apply if barrier.held => return Err("wiring is held for activation"),
                Publication::Apply
                    if managed && barrier.sequence != 0 && !update.preserves_bindings(entry) =>
                {
                    return Err("managed wiring requires an ordered activation")
                }
                Publication::Publish(_, _)
                    if !barrier.held && !update.preserves_bindings(entry) =>
                {
                    return Err("published wiring changed since activation")
                }
                _ => (),
            }
            remaining -= update.replacing;
            updates.push((&source.component, update));
        }
        if remaining + total > super::MAX_OWNED_INSTANCES {
            return Err("component wire limit reached");
        }
        // Linearize admission under the same lock as the binding changes.
        if let Some(permit) = permit {
            let mut permits = self.owner.wiring_permits.lock().unwrap();
            if !permits
                .remove(&permit.ticket)
                .is_some_and(|(issued, deadline)| {
                    issued == permit.fence && std::time::Instant::now() < deadline
                })
            {
                return Err("release wiring permit expired or invalid");
            }
        }
        let mut receipts = BTreeMap::new();
        if !matches!(action, Publication::Validate) {
            // All sources passed. Business lookup shares this lock and sees
            // either the old bindings or the complete replacement on this node.
            for (component, mut update) in updates {
                let entry = records.get_mut(component).expect("validated source");
                let barrier = &mut entry.wiring_barrier;
                if matches!(action, Publication::Publish(_, _)) && !barrier.held {
                    receipts.insert(component.clone(), update.addresses);
                    continue;
                }
                if let Publication::Hold(sequence, token) = action {
                    // Transfer the fence even on a replay that must leave admission open.
                    if let Some(fence) = fence {
                        barrier.epoch = fence.epoch;
                    }
                    // A replay can arrive after this node has published. Only
                    // a newer decision is allowed to close admission again.
                    if sequence > barrier.sequence {
                        barrier.sequence = sequence;
                        barrier.digest = Some(token);
                        barrier.held = true;
                    }
                    continue;
                }
                barrier.held = false;
                if managed {
                    entry.wires.retain(|_, b| !b.managed);
                }
                entry.wires.append(&mut update.bindings);
                receipts.insert(component.clone(), update.addresses);
            }
        }
        Ok(receipts)
    }

    fn prepare_aliases<'a>(
        &self,
        wiring: &'a ComponentWiring,
    ) -> Result<Vec<PreparedAlias<'a>>, &'static str> {
        let source = &wiring.source;
        let remote = self
            .remote
            .upgrade()
            .ok_or("source node transport unavailable")?;
        if source.node != remote.config.node_id {
            return Err("invalid wire count or source node");
        }
        let mut prepared = Vec::with_capacity(wiring.aliases.len());
        for (alias, target) in &wiring.aliases {
            if alias.len() > 4096
                || source.component.len() > 1024
                || parrot_app::manifest::wire_endpoint(&format!("{}:{}", source.component, alias))
                    .is_err()
                || parrot_app::manifest::wire_endpoint(&format!(
                    "{}:{}",
                    target.component, target.path
                ))
                .is_err()
            {
                return Err("invalid source alias or target instance");
            }
            let path = format!("/wiring/{}/{}", source.component, &alias["/user/".len()..]);
            if remote
                .local_actor_path(&format!("parrot://{}{path}", source.node))
                .is_none()
            {
                return Err("source alias path exceeds actor ACL limit");
            }
            if !remote
                .config
                .actor_acl
                .as_ref()
                .and_then(|acl| acl.0.get(&path))
                .is_some_and(|grants| !grants.is_empty())
            {
                return Err("source alias requires an explicit actor ACL grant");
            }
            let instance = if source.node == target.node {
                if !remote
                    .config
                    .actor_acl
                    .as_ref()
                    .is_some_and(|acl| acl.permits(&target.path, &source.node))
                {
                    return Err("target actor ACL denies the source node");
                }
                None
            } else {
                Some(
                    target
                        .connect(&remote)
                        .map_err(|_| "target node requires a direct mTLS connection")?,
                )
            };
            prepared.push(PreparedAlias {
                alias,
                path,
                target,
                instance,
            });
        }
        Ok(prepared)
    }

    fn plan_bindings(
        &self,
        records: &BTreeMap<String, super::Deployment>,
        source: &ComponentAddress,
        prepared: Vec<PreparedAlias<'_>>,
        managed: bool,
    ) -> Result<WireUpdate, &'static str> {
        if prepared.iter().any(|alias| {
            alias.instance.is_none() && local_instance(&self.ts, records, alias.target).is_none()
        }) {
            return Err("local target instance changed");
        }
        let Some(entry) = records.get(&source.component) else {
            return Err("source component absent");
        };
        let cohort = source.path == ComponentAddress::wiring_source_path(&source.component);
        let source_ready = if cohort {
            managed
                && entry.instances.len() == entry.command.instances.instance_count()
                && entry.instances.iter().all(super::Instance::admits_business)
        } else {
            entry
                .instances
                .iter()
                .any(|i| i.path == source.path && i.admits_business())
        };
        if !entry.committed || entry.generation.as_bytes() != &source.generation || !source_ready {
            return Err("source instance changed");
        }
        if prepared.iter().any(|alias| {
            entry
                .wires
                .get(&alias.path)
                .is_some_and(|b| b.managed != managed)
        }) {
            return Err("component alias belongs to a different wiring owner");
        }
        let replacing = if managed {
            entry.wires.values().filter(|b| b.managed).count()
        } else {
            prepared
                .iter()
                .filter(|alias| entry.wires.contains_key(&alias.path))
                .count()
        };
        let mut result = BTreeMap::new();
        let mut bindings = BTreeMap::new();
        for PreparedAlias {
            alias,
            path,
            target,
            instance,
        } in prepared
        {
            let member = (!cohort).then(|| source.path.clone());
            let (id, next_member) = if let Some(existing) = entry.wires.get(&path).filter(|b| {
                b.source_member == member
                    && b.target == *target
                    && match (&b.remote, &instance) {
                        (Some(old), Some(new)) => old.same_connection(new),
                        (None, None) => true,
                        _ => false,
                    }
            }) {
                (existing.id, existing.next_member)
            } else {
                (uuid::Uuid::new_v4(), 0)
            };
            bindings.insert(
                path.clone(),
                Binding {
                    managed,
                    id,
                    source_member: member,
                    next_member,
                    target: target.clone(),
                    remote: instance,
                },
            );
            result.insert(
                alias.to_owned(),
                ComponentAddress {
                    node: source.node.clone(),
                    component: source.component.clone(),
                    generation: *id.as_bytes(),
                    path,
                },
            );
        }
        Ok(WireUpdate {
            bindings,
            addresses: result,
            replacing,
        })
    }
}
