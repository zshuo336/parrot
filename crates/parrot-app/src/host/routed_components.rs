// SPDX-License-Identifier: AGPL-3.0-only
use crate::{assemble::AssemblingContext, cli::Error, manifest::AppManifest};
use parrot_api::{address::ActorRef, types::BoxedActorRef};
use parrot_remote::{routed_wire::RoutedWireEndpoint, wire_protection::WirePair};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, OnceLock, Weak},
};

pub(crate) type Published = HashMap<String, RoutedWireEndpoint>;

#[derive(Default)]
pub(crate) struct RoutedComponents {
    roots: HashSet<String>,
    pairs: HashMap<String, WirePair>,
    published: OnceLock<Weak<Published>>,
}

impl RoutedComponents {
    pub(crate) fn prepare(
        manifest: &AppManifest,
        node: &str,
        specs: Vec<(String, String, PathBuf)>,
    ) -> Result<Self, Error> {
        let mut routes = Self::default();
        for (component, source, file) in specs {
            if source == node {
                return Err("routed component requires a different source node".into());
            }
            if routes.pairs.contains_key(&component) {
                return Err(format!("duplicate routed component {component}").into());
            }
            let spec = manifest
                .components
                .iter()
                .find(|c| c.name == component)
                .ok_or_else(|| format!("unknown routed component {component}"))?;
            routes.roots.extend(spec.instance_paths()?);
            routes
                .pairs
                .insert(component, WirePair::from_file(source, &file)?);
        }
        Ok(routes)
    }

    pub(crate) fn pairs(&self) -> impl Iterator<Item = &WirePair> {
        self.pairs.values()
    }

    // Reserve descendants too: an ordinary inbound lookup or a gateway forward
    // must not expose a component's private children while its root is protected.
    pub(super) fn owns(&self, path: &str) -> bool {
        path.strip_prefix("/user/").is_some_and(|tail| {
            let end = tail.find('/').unwrap_or(tail.len());
            self.roots.contains(&path[.."/user/".len() + end])
        })
    }
    pub(super) fn lookup(&self, path: &str) -> Option<BoxedActorRef> {
        self.published
            .get()?
            .upgrade()?
            .get(path)
            .map(ActorRef::clone_boxed)
    }

    pub(crate) fn publish(
        &self,
        node: &str,
        context: &AssemblingContext,
    ) -> Result<Arc<Published>, Error> {
        let mut endpoints = HashMap::with_capacity(self.roots.len());
        for (name, pair) in &self.pairs {
            let paths = context
                .component_paths(name)
                .ok_or("missing assembled routed component paths")?;
            let actors = context
                .component_refs(name)
                .ok_or("missing assembled routed component references")?;
            if paths.len() != actors.len() {
                return Err("routed component path count mismatch".into());
            }
            for (path, actor) in paths.iter().zip(actors) {
                if !self.roots.contains(path) {
                    return Err("unexpected assembled routed component path".into());
                }
                let endpoint = RoutedWireEndpoint::new(
                    &format!("parrot://{node}{path}"),
                    Arc::from(actor.clone_boxed()),
                    pair.clone(),
                )?;
                endpoints.insert(path.clone(), endpoint);
            }
        }
        if endpoints.len() != self.roots.len() {
            return Err("missing routed component instance".into());
        }
        let endpoints = Arc::new(endpoints);
        // The host owns the references. A gateway actor may hold its remote
        // system, so the inbound lookup must not own those references in turn.
        self.published
            .set(Arc::downgrade(&endpoints))
            .map_err(|_| "routed components already published")?;
        Ok(endpoints)
    }
}
