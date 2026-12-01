// SPDX-License-Identifier: AGPL-3.0-only
use super::{ActorRegistryEntry, DynamicActorEntry, Mailbox, SystemError, ThreadActorSystem};
use crate::children::ChildLifetime;
use std::sync::Arc;

enum Member {
    Root(uuid::Uuid),
    Child(Arc<ChildLifetime>),
}

impl Member {
    fn matches(&self, entry: &DynamicActorEntry) -> bool {
        match self {
            Self::Root(watch) => entry.watches.common.id() == *watch,
            Self::Child(lifetime) => Arc::ptr_eq(lifetime, &entry.lifetime),
        }
    }
}

impl ThreadActorSystem {
    async fn sealed_tree_mailboxes(
        &self,
        root: &str,
        watch: uuid::Uuid,
    ) -> Result<Vec<Arc<dyn Mailbox>>, SystemError> {
        let mut pending = vec![(root.to_owned(), Member::Root(watch))];
        let mut mailboxes = Vec::new();
        while let Some((path, member)) = pending.pop() {
            let (mailbox, children) = {
                let registry = self.registry.read().unwrap();
                let actor = registry
                    .get(&path)
                    .and_then(ActorRegistryEntry::dynamic)
                    .filter(|entry| member.matches(entry))
                    .ok_or_else(|| {
                        SystemError::WorkerStateError(format!(
                            "cannot confirm a published dynamic mailbox for {path}"
                        ))
                    })?;
                (actor.mailbox.clone(), actor.children.clone())
            };
            if !mailbox.seal_business().await {
                return Err(SystemError::WorkerStateError(format!("cannot seal {path}")));
            }
            // seal precedes the membership snapshot. A child creation already
            // past admission publishes under the lock taken by drain_members.
            pending.extend(
                children
                    .drain_members()
                    .into_iter()
                    .map(|(path, lifetime)| (path, Member::Child(lifetime))),
            );
            mailboxes.push(mailbox);
        }
        Ok(mailboxes)
    }

    fn confirm_tree_workers(&self, mailboxes: &[Arc<dyn Mailbox>]) -> Result<(), SystemError> {
        let registry = self.registry.read().unwrap();
        for mailbox in mailboxes {
            let path = &mailbox.path().path;
            if !registry
                .get(path)
                .and_then(ActorRegistryEntry::dynamic)
                .is_some_and(|actor| Arc::ptr_eq(&actor.mailbox, mailbox))
            {
                return Err(SystemError::WorkerStateError(format!(
                    "worker changed during drain for {path}"
                )));
            }
        }
        Ok(())
    }

    /// Close admission on a dynamic root and its registered dynamic descendants.
    /// A pending, typed-channel or replaced member requires a fresh attempt or
    /// a different drain capability. A partial seal remains in force on error.
    pub async fn seal_dynamic_tree(
        &self,
        root: &str,
        watch: uuid::Uuid,
    ) -> Result<(), SystemError> {
        let mailboxes = self.sealed_tree_mailboxes(root, watch).await?;
        self.confirm_tree_workers(&mailboxes)
    }

    /// Seal the owned tree and wait for every selected worker to process its
    /// mailbox barrier. Supervised replacement workers inherit the seal.
    pub async fn drain_dynamic_tree(
        &self,
        root: &str,
        watch: uuid::Uuid,
    ) -> Result<(), SystemError> {
        let mailboxes = self.sealed_tree_mailboxes(root, watch).await?;
        for mailbox in &mailboxes {
            let path = &mailbox.path().path;
            mailbox
                .drain_business()
                .await
                .ok_or_else(|| {
                    SystemError::WorkerStateError(format!("cannot confirm drain for {path}"))
                })?
                .map_err(|error| SystemError::WorkerStateError(format!("drain {path}: {error}")))?;
        }
        self.confirm_tree_workers(&mailboxes)
    }
}
