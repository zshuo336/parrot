// SPDX-License-Identifier: AGPL-3.0-only
use crate::{
    ingress::unwind::Cleanup,
    mirror_control::target::{share_mailbox, MailboxReceipt},
    LocalLookup,
};
use parrot_api::address::ActorRef;
use std::{collections::BTreeMap, sync::Mutex};
use uuid::Uuid;

#[derive(Default)]
struct State {
    missing: bool,
    receipts: BTreeMap<Uuid, MailboxReceipt>,
}

#[derive(Default)]
pub(super) struct PathMailboxes(Mutex<State>);

impl PathMailboxes {
    // Only this policy's worker captures. A cancelled confirmation rejoins
    // the same shared futures after the policy's admissions have drained.
    pub(super) fn capture(
        &self,
        lookup: &dyn LocalLookup,
        path: &str,
        target: &dyn ActorRef,
    ) -> Option<Uuid> {
        let cleanup = Cleanup::default();
        let Some(id) = cleanup
            .call(|| target.death_watch().map(|w| w.id()))
            .ok()
            .flatten()
        else {
            self.0.lock().unwrap().missing = true;
            return None;
        };
        {
            let mut state = self.0.lock().unwrap();
            if state.missing || state.receipts.contains_key(&id) {
                return Some(id);
            }
            if state.receipts.len() >= 64 {
                state.missing = true;
                return Some(id);
            }
        }
        let receipt = cleanup.call(|| lookup.mirror_path_mailbox_receipt(path, target));
        let mut state = self.0.lock().unwrap();
        if let Ok(Some(receipt)) = receipt {
            state.receipts.insert(id, share_mailbox(receipt));
        } else {
            state.missing = true;
        }
        Some(id)
    }

    pub(super) async fn wait(&self) -> Result<(), String> {
        let receipts = {
            let state = self.0.lock().unwrap();
            if state.missing || state.receipts.is_empty() {
                return Err("legacy mirror lacks an exact local path mailbox receipt".into());
            }
            state.receipts.values().cloned().collect::<Vec<_>>()
        };
        for receipt in receipts {
            receipt.await?;
        }
        Ok(())
    }
}
