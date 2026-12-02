// SPDX-License-Identifier: AGPL-3.0-only
use super::{ActorRegistryEntry, Mailbox, SystemError, ThreadActorSystem};
use crate::children::{ChildLifetime, ChildScope};
use crate::thread::typed::TypedControl;
use std::sync::Arc;

enum Member {
    Root(uuid::Uuid),
    Child(Arc<ChildLifetime>),
}

impl Member {
    fn matches(&self, lifetime: &Arc<ChildLifetime>, watch: uuid::Uuid) -> bool {
        match self {
            Self::Root(expected) => *expected == watch,
            Self::Child(expected) => Arc::ptr_eq(expected, lifetime),
        }
    }
}

enum Worker {
    Dynamic(Arc<dyn Mailbox>),
    Typed(Arc<TypedControl>),
}

struct OwnedWorker {
    path: String,
    scope: Arc<ChildScope>,
    worker: Worker,
}

impl ThreadActorSystem {
    fn owned_worker(&self, path: String, member: Member) -> Result<OwnedWorker, SystemError> {
        let unknown = || {
            SystemError::WorkerStateError(format!("cannot confirm a published worker for {path}"))
        };
        let control = {
            let registry = self.registry.read().unwrap();
            match registry.get(&path) {
                Some(ActorRegistryEntry::Dynamic(actor))
                    if member.matches(&actor.lifetime, actor.watches.common.id()) =>
                {
                    return Ok(OwnedWorker {
                        path,
                        scope: actor.children.clone(),
                        worker: Worker::Dynamic(actor.mailbox.clone()),
                    });
                }
                Some(ActorRegistryEntry::Typed(actor)) => actor.control.clone(),
                _ => return Err(unknown()),
            }
        };
        let (lifetime, scope, watch) = control.ownership();
        if !member.matches(&lifetime, watch) {
            return Err(unknown());
        }
        Ok(OwnedWorker {
            path,
            scope,
            worker: Worker::Typed(control),
        })
    }

    async fn sealed_tree_workers(
        &self,
        root: &str,
        watch: uuid::Uuid,
    ) -> Result<Vec<OwnedWorker>, SystemError> {
        let mut pending = vec![(root.to_owned(), Member::Root(watch))];
        let mut workers = Vec::new();
        while let Some((path, member)) = pending.pop() {
            let node = self.owned_worker(path, member)?;
            match &node.worker {
                Worker::Dynamic(mailbox) => {
                    if !mailbox.seal_business().await {
                        return Err(SystemError::WorkerStateError(format!(
                            "cannot seal {}",
                            node.path
                        )));
                    }
                }
                Worker::Typed(control) => control.seal_business(),
            }
            // seal precedes the membership snapshot. A child creation already
            // past admission publishes under the lock taken by drain_members.
            pending.extend(
                node.scope
                    .drain_members()
                    .into_iter()
                    .map(|(path, lifetime)| (path, Member::Child(lifetime))),
            );
            workers.push(node);
        }
        Ok(workers)
    }

    fn confirm_tree_workers(&self, workers: &[OwnedWorker]) -> Result<(), SystemError> {
        for node in workers {
            let path = &node.path;
            let registered = {
                let registry = self.registry.read().unwrap();
                match (registry.get(path), &node.worker) {
                    (Some(ActorRegistryEntry::Dynamic(actor)), Worker::Dynamic(mailbox)) => {
                        Arc::ptr_eq(&actor.mailbox, mailbox)
                    }
                    (Some(ActorRegistryEntry::Typed(actor)), Worker::Typed(control)) => {
                        Arc::ptr_eq(&actor.control, control)
                    }
                    _ => false,
                }
            };
            // A typed control survives supervision; its child scope identifies
            // the actual generation. Consult it outside the registry lock.
            if !registered
                || matches!(&node.worker, Worker::Typed(control) if !Arc::ptr_eq(&node.scope, &control.ownership().1))
            {
                return Err(SystemError::WorkerStateError(format!(
                    "worker changed during drain for {path}"
                )));
            }
        }
        Ok(())
    }

    /// Close business admission on registered dynamic and typed-channel workers
    /// in the root's owned tree. Retry if a member is pending or replaced.
    /// A partial seal remains in force on error.
    pub async fn seal_dynamic_tree(
        &self,
        root: &str,
        watch: uuid::Uuid,
    ) -> Result<(), SystemError> {
        let workers = self.sealed_tree_workers(root, watch).await?;
        self.confirm_tree_workers(&workers)
    }

    /// Seal the owned tree and wait for every selected worker to process its
    /// mailbox barrier. Supervised replacement workers inherit the seal.
    pub async fn drain_dynamic_tree(
        &self,
        root: &str,
        watch: uuid::Uuid,
    ) -> Result<(), SystemError> {
        let workers = self.sealed_tree_workers(root, watch).await?;
        for node in &workers {
            let path = &node.path;
            match &node.worker {
                Worker::Typed(control) => control.wait_for_drain().await?,
                Worker::Dynamic(mailbox) => {
                    mailbox
                        .drain_business()
                        .await
                        .ok_or_else(|| {
                            SystemError::WorkerStateError(format!(
                                "cannot confirm drain for {path}"
                            ))
                        })?
                        .map_err(|error| {
                            SystemError::WorkerStateError(format!("drain {path}: {error}"))
                        })?;
                }
            }
        }
        self.confirm_tree_workers(&workers)
    }
}
