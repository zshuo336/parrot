// SPDX-License-Identifier: AGPL-3.0-only
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryOutcome {
    Committed,
    /// Durably admitted. The normal receiver must recover the transition.
    Pending,
    /// No record of this sequence in the inspected snapshot.
    Unrecorded,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct DeliveryInspection {
    pub outcome: DeliveryOutcome,
    pub committed_through: u64,
    pub stream_retired: bool,
    pub revision: u64,
}

impl TransactionalInbox {
    /// Inspect an idle receiver's authoritative directory by durable stream identity.
    /// Performs blocking I/O. Does not run the handler, clean temporary files or
    /// initialize an inbox. A copied or restored snapshot describes only its own history.
    pub fn inspect_delivery(
        directory: &Path,
        node: &str,
        path: &str,
        source: &str,
        session: &str,
        sequence: u64,
        limits: InboxLimits,
    ) -> Result<DeliveryInspection, InboxError> {
        limits.validate()?;
        if !valid_stream(source, session, sequence) {
            return Err(InboxError::Invalid("invalid delivery identity".into()));
        }
        let lock = open_regular(&directory.join(".parrot-inbox.lock"), OpenKind::Read)
            .map_err(InboxError::Storage)?;
        lock.try_lock_shared()
            .map_err(|e| InboxError::Storage(format!("inbox owner lock: {e}")))?;
        if lock.metadata().map_err(storage)?.len() != 0 {
            return Err(InboxError::Invalid(
                "inbox is initializing or awaiting transfer".into(),
            ));
        }
        let file = open_regular(&directory.join("inbox.state"), OpenKind::Read)
            .map_err(InboxError::Storage)?;
        // The previous owner may have exited after rename but before the directory sync.
        file.sync_all().map_err(storage)?;
        sync_dir(directory).map_err(InboxError::Storage)?;
        let (saved, pending) = snapshot::read_bound(file, node, path, limits)?;
        let store = Store {
            directory: directory.into(),
            saved,
            limits,
            owner: WalOwner {
                file: lock,
                pid: std::process::id(),
            },
        };
        store.validate_recovered()?;
        let key = (source.to_owned(), session.to_owned());
        let retired = store.saved.retired.get(&key);
        let committed_through = retired
            .or_else(|| store.saved.streams.get(&key))
            .copied()
            .unwrap_or(0);
        let mut outcome = if sequence <= committed_through {
            DeliveryOutcome::Committed
        } else {
            DeliveryOutcome::Unrecorded
        };
        if let Some(pending) = pending {
            let message = pending.message;
            if store.prepare(&message)?.is_none() {
                return Err(InboxError::Storage(
                    "pending sequence already committed".into(),
                ));
            }
            if message.source == source
                && message.session == session
                && message.sequence == sequence
            {
                outcome = DeliveryOutcome::Pending;
            }
        }
        Ok(DeliveryInspection {
            outcome,
            committed_through,
            stream_retired: retired.is_some(),
            revision: store.saved.revision,
        })
    }
}
