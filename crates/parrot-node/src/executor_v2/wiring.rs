// SPDX-License-Identifier: AGPL-3.0-only
use super::{failed_v2, v2_err, NodeComponentExecutor, NODE_OWNER, R};
use parrot_remote::component_instance::{ComponentAddress, ComponentInstance, ComponentWire};

pub(super) struct Binding {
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
            let source = entry.instances.iter().find(|i| {
                i.path == wire.source_path
                    && i.cleanup_error.is_none()
                    && !i.actor.passed_drain_barrier()
            })?;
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
        lookup().map(|(_, instance)| instance)
    }

    pub(super) fn install_wire(&self, req_id: u64, wire: &ComponentWire) -> R {
        let reject = |detail| failed_v2(req_id, v2_err::COMPONENT_CHANGED, detail);
        let Some(remote) = self.remote.upgrade() else {
            return reject("source node transport unavailable");
        };
        let source = &wire.source;
        let target = &wire.target;
        if wire.alias.len() > 4096
            || source.component.len() > 1024
            || parrot_app::manifest::wire_endpoint(&format!("{}:{}", source.component, wire.alias))
                .is_err()
            || remote.config.node_id != source.node
            || source.node == target.node
            || !target
                .path
                .strip_prefix("/user/")
                .is_some_and(|name| !name.is_empty() && !name.contains('/'))
        {
            return reject("invalid source alias or cross-node instance");
        }
        let path = format!(
            "/wiring/{}/{}",
            source.component,
            &wire.alias["/user/".len()..]
        );
        if remote
            .local_actor_path(&format!("parrot://{}{path}", source.node))
            .is_none()
        {
            return reject("source alias path exceeds actor ACL limit");
        }
        if !remote
            .config
            .actor_acl
            .as_ref()
            .and_then(|acl| acl.0.get(&path))
            .is_some_and(|grants| !grants.is_empty())
        {
            return reject("source alias requires an explicit actor ACL grant");
        }
        let Ok(instance) = target.connect(&remote) else {
            return reject("target node requires a direct mTLS connection");
        };
        let mut records = self.owner.records.lock().unwrap();
        let count: usize = records.values().map(|r| r.wires.len()).sum();
        let Some(entry) = records.get_mut(&source.component) else {
            return reject("source component absent");
        };
        if !entry.committed
            || entry.generation.as_bytes() != &source.generation
            || !entry.instances.iter().any(|i| {
                i.path == source.path
                    && i.cleanup_error.is_none()
                    && !i.actor.passed_drain_barrier()
            })
        {
            return reject("source instance changed");
        }
        let existing = entry.wires.get(&path);
        let id = if let Some(existing) = existing.filter(|b| {
            b.source_path == source.path
                && b.target == *target
                && b.instance.same_connection(&instance)
        }) {
            existing.id
        } else {
            if existing.is_none() && count >= super::MAX_OWNED_INSTANCES {
                return reject("component wire limit reached");
            }
            let id = uuid::Uuid::new_v4();
            entry.wires.insert(
                path.clone(),
                Binding {
                    id,
                    source_path: source.path.clone(),
                    target: target.clone(),
                    instance,
                },
            );
            id
        };
        R::WireBound {
            req_id,
            address: ComponentAddress {
                node: source.node.clone(),
                component: source.component.clone(),
                generation: *id.as_bytes(),
                path,
            },
        }
    }
}
