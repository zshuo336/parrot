// SPDX-License-Identifier: AGPL-3.0-only
use super::{
    hex_encode, protected::archive_keys, JsonlRecord, ReplayDirection, ReplayError, ReplayLimits,
    ReplayLog,
};
use bytes::Bytes;
use parrot_remote::capture::CapturedWire;
use parrot_remote::{
    frame::{flags, frame_type, PROTOCOL_VERSION},
    routed_wire::{RoutedArchive, CARRIER_KEY},
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

fn fail(seq: u64, reason: impl ToString) -> ReplayError {
    ReplayError::Delivery {
        seq,
        completed: 0,
        reason: reason.to_string(),
    }
}

struct Exchange {
    start: u64,
    end: u64,
    cid: u64,
    wire: CapturedWire,
    request: Bytes,
    reply: Bytes,
}

#[derive(Default)]
struct Leg {
    pending: HashMap<(u64, u64), (u64, Bytes, CapturedWire)>,
    complete: Vec<Exchange>,
}

impl Leg {
    fn observe(
        &mut self,
        record: &JsonlRecord,
        wire: &CapturedWire,
        payload: Bytes,
        request: bool,
    ) -> Result<(), ReplayError> {
        let id = (wire.connection, record.cid);
        if request {
            if self
                .pending
                .insert(id, (record.seq, payload, wire.clone()))
                .is_some()
            {
                return Err(fail(record.seq, "duplicate pending routed correlation"));
            }
        } else {
            let (start, request, wire) = self
                .pending
                .remove(&id)
                .ok_or_else(|| fail(record.seq, "orphan routed reply"))?;
            self.complete.push(Exchange {
                start,
                end: record.seq,
                cid: record.cid,
                wire,
                request,
                reply: payload,
            });
        }
        Ok(())
    }
}

impl ReplayLog {
    pub(crate) fn load_routed_capture(
        path: &Path,
        limits: ReplayLimits,
        hub: &str,
        source: &str,
        address: &str,
        files: &[PathBuf],
        direction: ReplayDirection,
    ) -> Result<Self, ReplayError> {
        let recorded = Self::load_capture_with_limits(path, limits)?;
        let keys = archive_keys(files, limits)?;
        let mut archive = RoutedArchive::new(source, address, keys.iter().map(|key| &**key))
            .map_err(|e| fail(0, e))?;
        let target = parrot_remote::node::node_of_path(address)
            .ok_or_else(|| fail(0, "invalid target address"))?;
        if hub == source || hub == target {
            return Err(fail(0, "expected distinct routed nodes"));
        }
        let mut incoming = Leg::default();
        let mut outgoing = Leg::default();
        let mut expanded = 0;
        for record in recorded.records {
            let seq = record.seq;
            let wire = record
                .wire
                .as_ref()
                .ok_or_else(|| fail(seq, "missing routed Wire metadata"))?;
            if wire.local_node != hub || wire.version != PROTOCOL_VERSION {
                return Err(fail(seq, "routed capture identity mismatch"));
            }
            match record.frame_type {
                frame_type::HANDSHAKE
                | frame_type::HANDSHAKE_ACK
                | frame_type::HEARTBEAT
                | frame_type::HEARTBEAT_ACK
                | frame_type::SYSTEM_EVENT
                | frame_type::ROUTE_HINT => continue,
                frame_type::ASK | frame_type::REPLY => {}
                _ => return Err(fail(seq, "unexpected frame in routed actor capture")),
            }
            let mut frame = record.frame(limits)?;
            frame
                .expand_zstd_payload(
                    parrot_remote::frame::MAX_FRAME_LEN,
                    limits
                        .max_payload_bytes
                        .min(limits.max_file_bytes - expanded),
                )
                .map_err(|e| fail(seq, e))?;
            expanded = expanded
                .checked_add(frame.payload.len())
                .filter(|n| *n <= limits.max_file_bytes)
                .ok_or_else(|| fail(seq, "expanded routed payload limit exceeded"))?;
            let request = record.frame_type == frame_type::ASK;
            frame.validate_payload_flags().map_err(|e| fail(seq, e))?;
            if frame.application_key() != CARRIER_KEY
                || (request && record.path != address)
                || frame.header.flags
                    & !(flags::TRACE_CONTEXT | flags::ACTOR_ORIGIN | flags::URGENT | flags::TRACING)
                    != 0
            {
                return Err(fail(seq, "unexpected business frame in routed capture"));
            }
            let from_source = wire.peer_node.as_deref() == Some(source);
            if (!from_source && wire.peer_node.as_deref() != Some(target))
                || request != ((record.dir == "rx") == from_source)
                || (request && wire.hop_count != u8::from(!from_source))
            {
                return Err(fail(seq, "routed carrier direction or peer mismatch"));
            }
            let payload = if request {
                frame.split_reply_to().map_err(|e| fail(seq, e))?.1
            } else {
                frame.payload
            };
            let leg = if from_source {
                &mut incoming
            } else {
                &mut outgoing
            };
            leg.observe(&record, wire, payload, request)?;
        }
        if let Some(seq) = incoming
            .pending
            .values()
            .chain(outgoing.pending.values())
            .map(|(s, _, _)| *s)
            .min()
        {
            return Err(fail(seq, "missing routed carrier reply"));
        }
        // The Hub allocates independent CIDs on each connection. Match the opaque
        // content across legs, then require the observed request/reply ordering.
        let mut original = HashMap::new();
        for call in incoming.complete {
            let id = Sha256::digest(&call.request);
            let seq = call.start;
            if original.insert(id, call).is_some() {
                return Err(fail(seq, "duplicate routed carrier request"));
            }
        }
        outgoing.complete.sort_unstable_by_key(|c| c.start);
        let mut records = Vec::new();
        for call in outgoing.complete {
            let src = original
                .remove(&Sha256::digest(&call.request))
                .ok_or_else(|| fail(call.start, "missing matching routed source request"))?;
            if src.start >= call.start
                || src.end <= call.end
                || src.request != call.request
                || src.reply != call.reply
            {
                return Err(fail(call.end, "routed relay legs disagree"));
            }
            if let Some(inner) = archive
                .exchange(&call.request, &call.reply)
                .map_err(|e| fail(call.end, e))?
            {
                let observed = match direction {
                    ReplayDirection::Rx => &src,
                    ReplayDirection::Tx => &call,
                };
                // Local replay consumes an inner request, never a carrier or its duplicate.
                let wire = CapturedWire {
                    version: inner.header.version,
                    flags: inner.header.flags,
                    hop_count: inner.header.hop_count,
                    hop_limit: inner.header.hop_limit,
                    wire_seq: inner.header.seq,
                    ..observed.wire.clone()
                };
                records.push(JsonlRecord {
                    seq: observed.start,
                    cid: observed.cid,
                    dir: direction.as_str().into(),
                    frame_type: inner.header.frame_type,
                    path: inner.path,
                    type_key: inner.type_key,
                    payload_hex: hex_encode(&inner.payload),
                    wire: Some(wire),
                });
            }
        }
        if let Some(seq) = original.values().map(|c| c.start).min() {
            return Err(fail(seq, "missing forwarded routed request"));
        }
        archive
            .finish()
            .map_err(|e| fail(records.last().map_or(0, |r| r.seq), e))?;
        if records.is_empty() {
            return Err(fail(0, "missing routed business request"));
        }
        records.sort_unstable_by_key(|r| r.seq);
        Ok(Self { records })
    }
}
