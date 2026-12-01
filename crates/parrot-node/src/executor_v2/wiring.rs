// SPDX-License-Identifier: AGPL-3.0-only
use super::{failed_v2, v2_err, NodeComponentExecutor, NODE_OWNER, R};
use parrot_remote::component_instance::{
    ComponentAddress, ComponentInstance, ComponentWire, ComponentWiring,
};
use std::collections::BTreeMap;

pub(super) struct Binding {
    pub(super) managed: bool,
    id: uuid::Uuid,
    source_path: String,
    target: ComponentAddress,
    instance: ComponentInstance,
}

impl NodeComponentExecutor {
    pub(crate) async fn node_wire(
        component: &str,
        binding: [u8; 16],
        path: &str,
    ) -> Option<ComponentInstance> {
        let owner = NODE_OWNER.get()?;
        let lookup = || {
            let records = owner.records.lock().unwrap();
            let entry = records.get(component)?;
            let wire = entry.wires.get(path)?;
            let source = entry
                .instances
                .iter()
                .find(|i| i.path == wire.source_path && i.admits_business())?;
            (entry.committed && wire.id.as_bytes() == &binding)
                .then(|| (source.clone(), wire.instance.clone()))
        };
        let (source, _) = lookup()?;
        if !tokio::time::timeout(
            std::time::Duration::from_secs(5),
            super::instance_alive(&source, None),
        )
        .await
        .ok()?
        {
            return None;
        }
        // The probe ran outside the owner lock. Retirement or a rebind during
        // the probe must win before a new forwarding request is admitted.
        lookup().map(|(source, target)| target.with_source_drain(source.actor.forwarding.clone()))
    }

    pub(super) fn install_wire(&self, req_id: u64, wire: &ComponentWire) -> R {
        match self.update_wires(
            &wire.source,
            std::iter::once((&wire.alias, &wire.target)),
            false,
        ) {
            Ok(mut addresses) => R::WireBound {
                req_id,
                address: addresses.remove(&wire.alias).expect("single wire receipt"),
            },
            Err(detail) => failed_v2(req_id, v2_err::COMPONENT_CHANGED, detail),
        }
    }

    pub(super) fn replace_manifest_wires(&self, req_id: u64, wiring: &ComponentWiring) -> R {
        match self.update_wires(&wiring.source, wiring.aliases.iter(), true) {
            Ok(addresses) => R::WiringReconciled { req_id, addresses },
            Err(detail) => failed_v2(req_id, v2_err::COMPONENT_CHANGED, detail),
        }
    }

    fn update_wires<'a>(
        &self,
        source: &ComponentAddress,
        aliases: impl ExactSizeIterator<Item = (&'a String, &'a ComponentAddress)>,
        managed: bool,
    ) -> Result<BTreeMap<String, ComponentAddress>, &'static str> {
        let remote = self
            .remote
            .upgrade()
            .ok_or("source node transport unavailable")?;
        if aliases.len() > super::MAX_OWNED_INSTANCES || source.node != remote.config.node_id {
            return Err("invalid wire count or source node");
        }
        let mut prepared = Vec::with_capacity(aliases.len());
        for (alias, target) in aliases {
            if alias.len() > 4096
                || source.component.len() > 1024
                || parrot_app::manifest::wire_endpoint(&format!("{}:{}", source.component, alias))
                    .is_err()
                || source.node == target.node
                || !target
                    .path
                    .strip_prefix("/user/")
                    .is_some_and(|name| !name.is_empty() && !name.contains('/'))
            {
                return Err("invalid source alias or cross-node instance");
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
            let Ok(instance) = target.connect(&remote) else {
                return Err("target node requires a direct mTLS connection");
            };
            prepared.push((alias, path, target, instance));
        }
        let mut records = self.owner.records.lock().unwrap();
        let count: usize = records.values().map(|r| r.wires.len()).sum();
        let Some(entry) = records.get_mut(&source.component) else {
            return Err("source component absent");
        };
        if !entry.committed
            || entry.generation.as_bytes() != &source.generation
            || !entry
                .instances
                .iter()
                .any(|i| i.path == source.path && i.admits_business())
        {
            return Err("source instance changed");
        }
        if prepared
            .iter()
            .any(|(_, path, _, _)| entry.wires.get(path).is_some_and(|b| b.managed != managed))
        {
            return Err("component alias belongs to a different wiring owner");
        }
        let replacing = if managed {
            entry.wires.values().filter(|b| b.managed).count()
        } else {
            prepared
                .iter()
                .filter(|(_, path, _, _)| entry.wires.contains_key(path))
                .count()
        };
        if count - replacing + prepared.len() > super::MAX_OWNED_INSTANCES {
            return Err("component wire limit reached");
        }
        let mut result = BTreeMap::new();
        let mut bindings = BTreeMap::new();
        for (alias, path, target, instance) in prepared {
            let id = if let Some(existing) = entry.wires.get(&path).filter(|b| {
                b.source_path == source.path
                    && b.target == *target
                    && b.instance.same_connection(&instance)
            }) {
                existing.id
            } else {
                uuid::Uuid::new_v4()
            };
            bindings.insert(
                path.clone(),
                Binding {
                    managed,
                    id,
                    source_path: source.path.clone(),
                    target: target.clone(),
                    instance,
                },
            );
            result.insert(
                alias.clone(),
                ComponentAddress {
                    node: source.node.clone(),
                    component: source.component.clone(),
                    generation: *id.as_bytes(),
                    path,
                },
            );
        }
        if managed {
            entry.wires.retain(|_, b| !b.managed);
        }
        entry.wires.append(&mut bindings);
        Ok(result)
    }
}
