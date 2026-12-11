// SPDX-License-Identifier: AGPL-3.0-only
use super::{ActorRegistryEntry, ThreadActorSystem};
use crate::children::ChildLifetime;
use parrot_api::address::ActorRef;
use std::collections::HashMap;
use std::sync::{
    Arc, OnceLock, Weak,
    atomic::{AtomicBool, Ordering},
};

#[derive(Debug)]
pub(super) struct FactoryGate(Arc<AtomicBool>);

/// Exact root paths awaiting handoff from a host factory on this engine.
/// Dropping the reservation releases every unconfirmed publication. Confirmed
/// identities retain their application gate through retirement.
#[must_use]
pub struct InboundRoots {
    system: Arc<ThreadActorSystem>,
    paths: Vec<(String, Weak<FactoryGate>)>,
}

fn take_reservation(
    roots: &mut HashMap<String, Arc<FactoryGate>>,
    path: &str,
    expected: &Weak<FactoryGate>,
) -> Option<Arc<FactoryGate>> {
    if roots
        .get(path)
        .is_some_and(|current| Arc::as_ptr(current) == expected.as_ptr())
    {
        roots.remove(path)
    } else {
        None
    }
}

impl Drop for InboundRoots {
    fn drop(&mut self) {
        let mut roots = self.system.factory_roots.lock().unwrap();
        for (path, token) in &self.paths {
            take_reservation(&mut roots, path, token);
        }
    }
}

#[derive(Debug, Default)]
struct Binding {
    pending: OnceLock<Weak<FactoryGate>>,
    owner: OnceLock<Arc<AtomicBool>>,
}

/// Inbound admission for a logical worker tree. Views acquired before the host
/// claims its root observe the same binding. Raw engine references remain usable
/// by lifecycle owners after public ingress closes.
#[derive(Clone, Debug, Default)]
pub struct IngressAdmission(Arc<Binding>);

impl IngressAdmission {
    pub fn is_open(&self) -> bool {
        // Consult the permanent binding last. Handoff may confirm the owner
        // and release the temporary reservation between these reads.
        self.0
            .pending
            .get()
            .and_then(Weak::upgrade)
            .is_none_or(|gate| gate.0.load(Ordering::Acquire))
            && self
                .0
                .owner
                .get()
                .is_none_or(|gate| gate.load(Ordering::Acquire))
    }
}

impl ThreadActorSystem {
    /// Reserve root publication across tasks before invoking the factory.
    /// Existing actors are only adopted if the factory returns their identity.
    pub fn reserve_inbound_roots(
        self: &Arc<Self>,
        paths: &[String],
        gate: Arc<AtomicBool>,
    ) -> Result<InboundRoots, &'static str> {
        let mut reservation = InboundRoots {
            system: self.clone(),
            paths: Vec::with_capacity(paths.len()),
        };
        let mut roots = self.factory_roots.lock().unwrap();
        for path in paths {
            if roots.contains_key(path) {
                return Err("an application factory is already creating this root");
            }
            let token = Arc::new(FactoryGate(gate.clone()));
            reservation
                .paths
                .push((path.clone(), Arc::downgrade(&token)));
            roots.insert(path.clone(), token);
        }
        Ok(reservation)
    }

    pub(in crate::thread) fn bind_publishing_root(&self, path: &str, lifetime: &ChildLifetime) {
        if lifetime.is_root()
            && let Some(gate) = self.factory_roots.lock().unwrap().get(path)
        {
            lifetime
                .ingress
                .0
                .pending
                .get_or_init(|| Arc::downgrade(gate));
        }
    }
    /// Snapshot the exact registered reference and its tree's inbound gate
    /// together, including a reference obtained while initialization is pending.
    pub fn inbound_actor(&self, path: &str) -> Option<(Arc<dyn ActorRef>, IngressAdmission)> {
        let registry = self.registry.read().unwrap();
        let entry = registry.get(path)?;
        Some((entry.actor_ref(), entry.lifetime().ingress.clone()))
    }
}

impl ActorRegistryEntry {
    fn lifetime(&self) -> &ChildLifetime {
        match self {
            Self::Dynamic(actor) => &actor.lifetime,
            Self::Pending(actor) => &actor.lifetime,
            Self::Instance(actor) => &actor.lifetime,
            Self::Typed(actor) => actor.control.lifetime(),
        }
    }
}

impl InboundRoots {
    /// Associate only a factory's actual registered worker with its host. A
    /// custom reference without a matching runtime identity has its own ingress.
    pub fn confirm(&self, index: usize, owner: &dyn ActorRef) -> Result<(), &'static str> {
        let (path, token) = self.paths.get(index).ok_or("unknown factory root")?;
        // Release only this path. Its old publications keep observing the
        // provisional gate until the identity check and adoption are finished.
        let pending = take_reservation(&mut self.system.factory_roots.lock().unwrap(), path, token)
            .ok_or("factory root already handed off")?;
        let snapshot = {
            let registry = self.system.registry.read().unwrap();
            registry.get(path).map(|entry| {
                let lifetime = entry.lifetime();
                (
                    entry.actor_ref(),
                    lifetime.ingress.clone(),
                    lifetime.is_root(),
                )
            })
        };
        let Some((registered, admission, root)) = snapshot else {
            return Ok(());
        };
        let Some(watch) = owner.death_watch() else {
            return Ok(());
        };
        if !registered
            .death_watch()
            .is_some_and(|current| current.id() == watch.id())
        {
            return Ok(());
        }
        let gate = &pending.0;
        if !root
            && !admission
                .0
                .owner
                .get()
                .is_some_and(|bound| Arc::ptr_eq(bound, gate))
        {
            return Err("a child cannot be adopted independently of its parent");
        }
        if Arc::ptr_eq(admission.0.owner.get_or_init(|| gate.clone()), gate) {
            Ok(())
        } else {
            Err("worker tree already belongs to another ingress owner")
        }
    }
}
