// SPDX-License-Identifier: AGPL-3.0-only
//! The pending format wraps the last committed snapshot and one admitted
//! envelope. Replacing it with a v1 snapshot commits and retires that envelope
//! in the same rename. Old readers reject a pending snapshot.
use super::{crc32, storage, DurableEnvelope, InboxError, InboxLimits, Saved, Watermarks};
use bytes::Bytes;
use parrot_api::trace::{TraceContext, TraceParent};
use std::{fs::File, io::Read};

const COMMITTED: &[u8; 8] = b"PINBOX1\0";
const PENDING: &[u8; 8] = b"PINBOX2\0";
// Envelope length followed by a trace ID and a parent span ID (all zero if absent).
const PREFIX: usize = 4 + 16 + 8;

pub(super) struct Pending {
    pub message: DurableEnvelope,
    pub context: Option<TraceContext>,
}

pub(super) enum Write<'a> {
    Accept(&'a DurableEnvelope),
    Commit,
    Reject,
    Retire,
    Migrate,
}

impl Write<'_> {
    pub fn encode(&self, state: Vec<u8>) -> Result<(&'static [u8; 8], Vec<u8>), InboxError> {
        let Self::Accept(message) = self else {
            return Ok((COMMITTED, state));
        };
        let envelope = message.encode().map_err(InboxError::Invalid)?;
        let mut body = Vec::with_capacity(PREFIX + envelope.len() + state.len());
        body.extend_from_slice(&(envelope.len() as u32).to_le_bytes());
        if let Some(context) = TraceContext::current() {
            body.extend_from_slice(&context.trace_id());
            body.extend_from_slice(&context.span_id());
        } else {
            body.extend_from_slice(&[0; 24]);
        }
        body.extend_from_slice(&envelope);
        body.extend_from_slice(&state);
        Ok((PENDING, body))
    }

    pub fn phases(&self) -> (&'static str, &'static str) {
        match self {
            Self::Accept(_) => ("inbox.accept_file_sync", "inbox.accept_directory_sync"),
            Self::Commit => ("inbox.file_sync", "inbox.directory_sync"),
            Self::Reject => ("inbox.reject_file_sync", "inbox.reject_directory_sync"),
            Self::Retire => ("inbox.retire_file_sync", "inbox.retire_directory_sync"),
            Self::Migrate => ("inbox.migrate_file_sync", "inbox.migrate_directory_sync"),
        }
    }
}

pub(super) fn encode_state(saved: &Saved, limits: InboxLimits) -> Result<Vec<u8>, InboxError> {
    fn bounded(value: impl serde::Serialize, cap: usize) -> Result<Vec<u8>, InboxError> {
        let mut counter = super::super::SizeCounter { size: 12, cap };
        let config = bincode::config::standard();
        bincode::serde::encode_into_std_write(&value, &mut counter, config)
            .map_err(|_| InboxError::Capacity)?;
        bincode::serde::encode_to_vec(value, config).map_err(|e| InboxError::Storage(e.to_string()))
    }
    if saved.version == 1 {
        bounded(saved, limits.max_snapshot_bytes)
    } else {
        bounded((saved, saved.retired.as_ref()), limits.max_snapshot_bytes)
    }
}

pub(super) fn decode_state(bytes: &[u8], limits: InboxLimits) -> Result<Saved, InboxError> {
    use parrot_api::message::{serde_remote_deserialize_with_limits as decode, RemoteDecodeLimits};
    // Four visits per stream. V2 adds an outer tuple and the retirement map.
    let map_budget = limits.max_streams.min(limits.max_snapshot_bytes) * 4;
    let mut budget = RemoteDecodeLimits {
        max_payload_bytes: limits.max_snapshot_bytes,
        max_values: map_budget + 7,
        ..Default::default()
    };
    match bytes.first() {
        Some(1) => decode(bytes, budget).map_err(InboxError::Storage),
        Some(2) => {
            budget.max_values += map_budget + 2;
            let (mut saved, retired): (Saved, Watermarks) =
                decode(bytes, budget).map_err(InboxError::Storage)?;
            if retired.is_empty() {
                return Err(InboxError::Storage("empty retirement archive".into()));
            }
            saved.retired = retired.into();
            Ok(saved)
        }
        _ => Err(InboxError::Storage(
            "unsupported inbox snapshot version".into(),
        )),
    }
}

pub(super) fn read(
    mut file: File,
    limits: InboxLimits,
) -> Result<(Bytes, Option<Pending>), InboxError> {
    let corrupt = || InboxError::Storage("corrupt inbox snapshot".into());
    let mut header = [0u8; 12];
    file.read_exact(&mut header).map_err(storage)?;
    let magic: &[u8; 8] = header[..8].try_into().unwrap();
    let state_limit = limits
        .max_snapshot_bytes
        .checked_sub(header.len())
        .ok_or(InboxError::Capacity)?;
    let envelope_limit = (limits.command_bytes as usize).min(crate::frame::MAX_FRAME_LEN as usize);
    let limit = match magic {
        COMMITTED => state_limit,
        PENDING => state_limit + PREFIX + envelope_limit,
        _ => return Err(corrupt()),
    };
    let mut body = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut body)
        .map_err(storage)?;
    if body.len() > limit || crc32(&body) != u32::from_le_bytes(header[8..].try_into().unwrap()) {
        return Err(corrupt());
    }
    let body = Bytes::from(body);
    if magic == COMMITTED {
        return Ok((body, None));
    }
    let prefix = body.get(..PREFIX).ok_or_else(corrupt)?;
    let len = u32::from_le_bytes(prefix[..4].try_into().unwrap()) as usize;
    if len > envelope_limit || len > body.len() - PREFIX || body.len() - PREFIX - len > state_limit
    {
        return Err(corrupt());
    }
    let context = if prefix[4..] == [0; 24] {
        None
    } else {
        let parent = TraceParent::new(
            prefix[4..20].try_into().unwrap(),
            prefix[20..].try_into().unwrap(),
        )
        .map_err(|_| corrupt())?;
        Some(TraceContext::remote_parent(parent))
    };
    let end = PREFIX + len;
    let message = DurableEnvelope::decode(body.slice(PREFIX..end)).map_err(InboxError::Storage)?;
    Ok((body.slice(end..), Some(Pending { message, context })))
}

pub(super) fn read_bound(
    file: File,
    node: &str,
    path: &str,
    limits: InboxLimits,
) -> Result<(Saved, Option<Pending>), InboxError> {
    let (bytes, pending) = read(file, limits)?;
    let saved = decode_state(&bytes, limits)?;
    if saved.node != node || saved.path != path {
        return Err(InboxError::Invalid(
            "saved receiver binding mismatch".into(),
        ));
    }
    Ok((saved, pending))
}
