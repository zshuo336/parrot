// SPDX-License-Identifier: AGPL-3.0-only
use super::{MirrorControlReply as Reply, MirrorSessionId};
use crate::ingress::unwind::{self, Cleanup};
use crate::{component_instance::ComponentAddress, LocalLookup};
use futures::{
    future::{BoxFuture, Shared},
    FutureExt,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub(crate) const KEY: &str = "bin:parrot.mirror.TargetAdmission#v1";
const PERMITS: u32 = 65536;

struct Captured(Option<BoxFuture<'static, Result<(), String>>>);
pub(crate) type MailboxReceipt = Shared<BoxFuture<'static, Result<(), String>>>;

pub(crate) fn share_mailbox(mailbox: BoxFuture<'static, Result<(), String>>) -> MailboxReceipt {
    Captured(Some(mailbox)).wait().boxed().shared()
}
impl Drop for Captured {
    fn drop(&mut self) {
        Cleanup::default().dispose(self.0.take());
    }
}

impl Captured {
    async fn wait(mut self) -> Result<(), String> {
        let cleanup = Cleanup::default();
        let outcome = unwind::run(&cleanup, || self.0.take().expect("captured mailbox")).await;
        if cleanup.failed() {
            return Err("target mailbox receipt panicked".into());
        }
        outcome.map_err(|_| "target mailbox receipt panicked")?
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MirrorTarget {
    pub source: String,
    pub source_session: MirrorSessionId,
    pub address: ComponentAddress,
}

impl MirrorTarget {
    pub(super) fn validate(&self) -> Result<(), String> {
        parrot_config::endpoint::validate_node_id(&self.source).map_err(|e| e.to_string())?;
        if self.source_session.sequence == 0 {
            return Err("invalid mirror source identity".into());
        }
        crate::mirror::instance_shadow(&self.address)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

struct Binding {
    target: MirrorTarget,
    closing: bool,
    admissions: Arc<Semaphore>,
    mailbox: MailboxReceipt,
    view: Result<Option<parrot_api::published_state::StateView>, &'static str>,
}

#[derive(Default)]
struct State {
    closed: bool,
    issued: u64,
    bindings: BTreeMap<u64, Binding>,
}

pub(crate) struct Targets {
    incarnation: [u8; 16],
    state: Mutex<State>,
    pub(crate) journal: Option<Arc<super::target_journal::TargetJournal>>,
}

impl Default for Targets {
    fn default() -> Self {
        Self {
            incarnation: *uuid::Uuid::new_v4().as_bytes(),
            state: Default::default(),
            journal: None,
        }
    }
}

impl Targets {
    pub fn read_state(
        &self,
        session: MirrorSessionId,
        target: MirrorTarget,
        expected: Option<uuid::Uuid>,
    ) -> Result<Reply, String> {
        let state = self.state.lock().unwrap();
        let binding = self
            .open_binding(&state, session)
            .filter(|binding| binding.target == target)
            .ok_or("mirror target binding is unavailable")?;
        let view = binding
            .view
            .as_ref()
            .map_err(|reason| reason.to_string())?
            .as_ref();
        if expected.is_some() && view.map(|v| v.id()) != expected {
            return Err("shadow state view no longer matches".into());
        }
        let business_state = match view {
            Some(v) => Some(super::PublishedValue {
                view_id: v.id(),
                value: v
                    .read()
                    .ok_or("shadow state publisher retired")?
                    .to_string(),
            }),
            None => None,
        };
        Ok(Reply::TargetState {
            session,
            target,
            business_state,
        })
    }

    pub fn inspect(&self, session: MirrorSessionId, target: MirrorTarget) -> Result<Reply, String> {
        if session.incarnation != self.incarnation
            && self.journal.as_ref().is_some_and(|log| {
                log.retired(&super::target_journal::Scope {
                    slot: session,
                    target: target.clone(),
                })
            })
        {
            return Ok(Reply::Retired { session });
        }
        let state = self.state.lock().unwrap();
        if state.closed
            || session.incarnation != self.incarnation
            || session.sequence > state.issued
        {
            return Err("target slot status unknown".into());
        }
        match state.bindings.get(&session.sequence) {
            Some(binding) if binding.target == target && binding.closing => {
                Err("target slot is closing".into())
            }
            Some(binding) if binding.target == target => Ok(Reply::BoundTarget { session, target }),
            _ => Ok(Reply::Retired { session }),
        }
    }
    pub fn close_admission(&self) {
        self.state.lock().unwrap().closed = true;
    }
    pub fn candidate(&self) -> Result<Reply, String> {
        let sequence = self
            .state
            .lock()
            .unwrap()
            .issued
            .checked_add(1)
            .ok_or("mirror target slots exhausted")?;
        Ok(Reply::Candidate {
            session: MirrorSessionId {
                incarnation: self.incarnation,
                sequence,
            },
        })
    }

    pub fn bind(
        &self,
        session: MirrorSessionId,
        target: MirrorTarget,
        local: &dyn LocalLookup,
    ) -> Result<Reply, String> {
        let validate = |state: &State| {
            if state.closed {
                return Err("target control closed");
            }
            if session.incarnation != self.incarnation {
                return Err("unknown target incarnation");
            }
            if let Some(existing) = state.bindings.get(&session.sequence) {
                return if existing.target != target {
                    Ok(Some(Reply::Retired { session }))
                } else if !existing.closing {
                    Ok(Some(Reply::BoundTarget {
                        session,
                        target: target.clone(),
                    }))
                } else {
                    Err("target slot is closing")
                };
            }
            if session.sequence <= state.issued {
                return Ok(Some(Reply::Retired { session }));
            }
            if state.issued.checked_add(1) != Some(session.sequence) || state.bindings.len() >= 64 {
                return Err("target slot is unavailable");
            }
            Ok(None)
        };
        let reply = Reply::BoundTarget {
            session,
            target: target.clone(),
        };
        if let Some(existing) = validate(&self.state.lock().unwrap())? {
            return Ok(existing);
        }
        // Capture the exact mailbox before publication. Poll only after all
        // admitted delivery futures retire, even if the Close waiter is lost.
        let mailbox = Cleanup::default()
            .call(|| local.mirror_mailbox_receipt(&target.address))
            .map_err(|_| "target mailbox capture panicked")?
            .ok_or("exact target mailbox receipt unavailable")?;
        let mailbox = share_mailbox(mailbox);
        let view = Cleanup::default()
            .call(|| local.mirror_state_view(&target.address))
            .map_err(|_| "shadow state capability lookup panicked");
        let mut state = self.state.lock().unwrap();
        if let Some(existing) = validate(&state)? {
            return Ok(existing);
        }
        state.bindings.insert(
            session.sequence,
            Binding {
                target,
                closing: false,
                admissions: Arc::new(Semaphore::new(PERMITS as usize)),
                mailbox,
                view,
            },
        );
        state.issued = session.sequence;
        Ok(reply)
    }

    pub fn admit(
        &self,
        id: MirrorSessionId,
        source: &str,
        path: &str,
        message: &crate::component_instance::InstanceMessage<'_>,
    ) -> Option<(OwnedSemaphorePermit, Option<super::target_journal::Scope>)> {
        let state = self.state.lock().unwrap();
        let entry = self.open_binding(&state, id)?;
        let target = &entry.target;
        if source == target.address.node
            || source != target.source
            || path != target.address.path
            || message.component != target.address.component
            || message.generation != target.address.generation
        {
            return None;
        }
        Some((
            entry.admissions.clone().try_acquire_owned().ok()?,
            self.journal.as_ref().map(|_| super::target_journal::Scope {
                slot: id,
                target: target.clone(),
            }),
        ))
    }

    pub fn admit_local(
        &self,
        id: MirrorSessionId,
        address: &ComponentAddress,
        source_session: Option<MirrorSessionId>,
    ) -> Option<OwnedSemaphorePermit> {
        let state = self.state.lock().unwrap();
        let binding = self.local_binding(&state, id, address, source_session)?;
        binding.admissions.clone().try_acquire_owned().ok()
    }

    pub fn has_local_binding(
        &self,
        id: MirrorSessionId,
        address: &ComponentAddress,
        source_session: Option<MirrorSessionId>,
    ) -> bool {
        let state = self.state.lock().unwrap();
        self.local_binding(&state, id, address, source_session)
            .is_some()
    }

    fn local_binding<'a>(
        &self,
        state: &'a State,
        id: MirrorSessionId,
        address: &ComponentAddress,
        source_session: Option<MirrorSessionId>,
    ) -> Option<&'a Binding> {
        self.open_binding(state, id).filter(|entry| {
            entry.target.source == address.node
                && entry.target.address == *address
                && source_session.is_none_or(|session| session == entry.target.source_session)
        })
    }

    fn open_binding<'a>(&self, state: &'a State, id: MirrorSessionId) -> Option<&'a Binding> {
        let entry = state.bindings.get(&id.sequence)?;
        (!state.closed && id.incarnation == self.incarnation && !entry.closing).then_some(entry)
    }

    pub async fn retire(
        &self,
        id: MirrorSessionId,
        target: &MirrorTarget,
    ) -> Result<Reply, String> {
        let reply = Reply::Retired { session: id };
        if id.incarnation != self.incarnation
            && self.journal.as_ref().is_some_and(|log| {
                log.retired(&super::target_journal::Scope {
                    slot: id,
                    target: target.clone(),
                })
            })
        {
            return Ok(reply);
        }
        let (admissions, mailbox) = {
            let mut state = self.state.lock().unwrap();
            if id.incarnation != self.incarnation || id.sequence == 0 {
                return Err("unknown target incarnation or slot".into());
            }
            if state.issued.checked_add(1) == Some(id.sequence) {
                // Bind may still be in flight. Consume its not-yet-issued slot.
                state.issued = id.sequence;
                return Ok(reply);
            }
            if id.sequence > state.issued {
                return Err("unknown target slot".into());
            }
            let Some(entry) = state.bindings.get_mut(&id.sequence) else {
                return Ok(reply);
            };
            if entry.target != *target {
                return Ok(reply);
            } // This immutable slot belongs to a competing allocation.
            entry.closing = true;
            (entry.admissions.clone(), entry.mailbox.clone())
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            let _exclusive = admissions
                .acquire_many_owned(PERMITS)
                .await
                .map_err(|_| "target admissions abandoned")?;
            mailbox.await
        })
        .await
        .map_err(|_| "target mailbox retirement timed out")??;
        if let Some(journal) = &self.journal {
            journal
                .retire(super::target_journal::Scope {
                    slot: id,
                    target: target.clone(),
                })
                .await?;
        }
        let retired = self.state.lock().unwrap().bindings.remove(&id.sequence);
        drop(retired);
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    #[derive(Default)]
    struct Mailbox {
        waits: Arc<AtomicUsize>,
        done: Arc<Notify>,
    }
    #[async_trait::async_trait]
    impl LocalLookup for Mailbox {
        async fn lookup(&self, _: &str) -> Option<parrot_api::types::BoxedActorRef> {
            None
        }
        fn mirror_mailbox_receipt(
            &self,
            _: &ComponentAddress,
        ) -> Option<BoxFuture<'static, Result<(), String>>> {
            let waits = self.waits.clone();
            let done = self.done.clone();
            Some(
                async move {
                    waits.fetch_add(1, Ordering::SeqCst);
                    done.notified().await;
                    Ok(())
                }
                .boxed(),
            )
        }
    }
    fn target() -> MirrorTarget {
        MirrorTarget {
            source: "source".into(),
            source_session: MirrorSessionId {
                incarnation: [1; 16],
                sequence: 1,
            },
            address: ComponentAddress {
                node: "target".into(),
                component: "worker".into(),
                generation: [2; 16],
                path: "/user/worker".into(),
            },
        }
    }
    #[tokio::test]
    async fn close_rejects_late_admissions_and_rejoins_the_original_mailbox() {
        let targets = Targets::default();
        let local = Mailbox::default();
        let target = target();
        let id = targets.candidate().unwrap().session();
        let msg = crate::component_instance::InstanceMessage {
            generation: target.address.generation,
            component: "worker",
            key: "work",
            payload: &[],
        };
        targets.bind(id, target.clone(), &local).unwrap();
        let admit = || targets.admit(id, "source", "/user/worker", &msg);
        let pending = admit().unwrap();
        assert!(targets
            .admit(id, "different", "/user/worker", &msg)
            .is_none());
        let mut close = Box::pin(targets.retire(id, &target));
        assert!(futures::poll!(&mut close).is_pending());
        assert!(admit().is_none());
        assert_eq!(local.waits.load(Ordering::SeqCst), 0);
        drop(pending);
        assert!(futures::poll!(&mut close).is_pending());
        assert_eq!(local.waits.load(Ordering::SeqCst), 1);
        drop(close);
        local.done.notify_one();
        assert_eq!(
            targets.retire(id, &target).await.unwrap(),
            Reply::Retired { session: id }
        );
        assert_eq!(
            targets.retire(id, &target).await.unwrap(),
            Reply::Retired { session: id }
        );
        assert!(admit().is_none());
        assert_eq!(local.waits.load(Ordering::SeqCst), 1);
    }
    #[tokio::test]
    async fn colocated_binding_admits_only_its_local_instance() {
        let targets = Targets::default();
        let local = Mailbox::default();
        let mut binding = target();
        binding.source.clone_from(&binding.address.node);
        let slot = targets.candidate().unwrap().session();
        targets.bind(slot, binding.clone(), &local).unwrap();
        let original = &binding.address;
        let message = crate::component_instance::InstanceMessage {
            generation: original.generation,
            component: &original.component,
            key: "work",
            payload: &[],
        };
        assert!(targets
            .admit(slot, &binding.source, &original.path, &message)
            .is_none());
        let mut replaced = original.clone();
        replaced.generation[0] ^= 1;
        assert!(targets.admit_local(slot, &replaced, None).is_none());
        let mut wrong_source = binding.source_session;
        wrong_source.sequence += 1;
        assert!(!targets.has_local_binding(slot, original, Some(wrong_source)));
        assert!(targets.has_local_binding(slot, original, Some(binding.source_session)));
        assert!(targets
            .admit_local(slot, original, Some(wrong_source))
            .is_none());
        let permit = targets
            .admit_local(slot, original, Some(binding.source_session))
            .unwrap();
        let mut close = Box::pin(targets.retire(slot, &binding));
        assert!(futures::poll!(&mut close).is_pending());
        assert!(targets.admit_local(slot, original, None).is_none());
        drop(permit);
        local.done.notify_one();
        close.await.unwrap();
        assert!(targets.admit_local(slot, original, None).is_none());
    }

    #[tokio::test]
    async fn close_before_bind_consumes_only_the_requested_slot() {
        let targets = Targets::default();
        let local = Mailbox::default();
        let owner = target();
        let first = targets.candidate().unwrap().session();
        targets.retire(first, &owner).await.unwrap();
        assert_eq!(
            targets.bind(first, owner.clone(), &local).unwrap(),
            Reply::Retired { session: first }
        );
        let second = targets.candidate().unwrap().session();
        let reply = targets.bind(second, owner.clone(), &local).unwrap();
        let mut competitor = owner.clone();
        competitor.source_session.sequence += 1;
        assert_eq!(
            targets.bind(second, competitor.clone(), &local).unwrap(),
            Reply::Retired { session: second }
        );
        targets.retire(second, &competitor).await.unwrap();
        assert_eq!(targets.bind(second, owner, &local).unwrap(), reply);
    }
}
