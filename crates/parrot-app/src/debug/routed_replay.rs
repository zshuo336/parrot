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
    collections::{HashMap, HashSet},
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

pub(crate) struct RoutedInput {
    pub hub: String,
    pub source: String,
    pub address: String,
    pub selective: bool,
    pub next_hubs: Vec<(String, PathBuf)>,
}

struct Hub<'a> {
    local: &'a str,
    upstream: &'a str,
    downstream: &'a str,
    address: &'a str,
    hop: u8,
}

fn expanded_frame(
    record: &JsonlRecord,
    limits: ReplayLimits,
    used: &mut usize,
) -> Result<parrot_remote::frame::Frame, ReplayError> {
    let mut frame = record.frame(limits)?;
    frame
        .expand_zstd_payload(
            parrot_remote::frame::MAX_FRAME_LEN,
            limits.max_payload_bytes.min(limits.max_file_bytes - *used),
        )
        .map_err(|e| fail(record.seq, e))?;
    *used = used
        .checked_add(frame.payload.len())
        .filter(|n| *n <= limits.max_file_bytes)
        .ok_or_else(|| fail(record.seq, "expanded routed payload limit exceeded"))?;
    Ok(frame)
}

impl Hub<'_> {
    fn select(
        &self,
        records: Vec<JsonlRecord>,
        limits: ReplayLimits,
        expanded: &mut usize,
        upstream_selected: impl Fn(&sha2::digest::Output<Sha256>) -> bool,
    ) -> Result<Vec<JsonlRecord>, ReplayError> {
        let mut origins = HashMap::new();
        let mut pending = HashMap::new();
        let mut selected = Vec::new();
        for record in records {
            let seq = record.seq;
            let wire = record
                .wire
                .as_ref()
                .ok_or_else(|| fail(seq, "missing routed Wire metadata"))?;
            if wire.local_node != self.local || wire.version != PROTOCOL_VERSION {
                return Err(fail(seq, "routed capture identity mismatch"));
            }
            let peer = wire.peer_node.as_deref();
            let incoming = record.dir == "rx";
            let source_link = peer == Some(self.upstream);
            let target_link = peer == Some(self.downstream);
            let id = (wire.connection, record.cid);
            let keep = match record.frame_type {
                frame_type::ASK => {
                    // The forward has a new CID. Attribute it to the observed ingress
                    // before looking at replies, which can share the same reply path
                    // across actors. An unmatched forward cannot be classified safely.
                    let candidate = record.path == self.address && (incoming || target_link);
                    let mut keep = false;
                    if candidate {
                        let frame = expanded_frame(&record, limits, expanded)?;
                        if frame.application_key() == CARRIER_KEY {
                            frame.validate_payload_flags().map_err(|e| fail(seq, e))?;
                            let (_, body) = frame.split_reply_to().map_err(|e| fail(seq, e))?;
                            let digest = Sha256::digest(&body);
                            if incoming {
                                if peer.is_none() {
                                    return Err(fail(seq, "missing routed ingress peer"));
                                }
                                keep = source_link && upstream_selected(&digest);
                                if origins.insert(digest, keep).is_some() {
                                    return Err(fail(seq, "ambiguous routed ingress"));
                                }
                            } else {
                                keep = origins.remove(&digest).ok_or_else(|| {
                                    fail(seq, "missing matching routed source request")
                                })?;
                            }
                        }
                    }
                    if ((incoming && source_link) || (!incoming && target_link))
                        && pending.insert(id, keep).is_some()
                    {
                        return Err(fail(seq, "ambiguous routed correlation"));
                    }
                    keep
                }
                frame_type::REPLY | frame_type::REPLY_ERR
                    if (!incoming && source_link) || (incoming && target_link) =>
                {
                    match pending.remove(&id) {
                        Some(keep) => keep,
                        None if record.type_key == CARRIER_KEY => {
                            return Err(fail(seq, "orphan routed reply"))
                        }
                        None => false,
                    }
                }
                _ => false,
            };
            if keep {
                selected.push(record);
            }
        }
        Ok(selected)
    }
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

impl Hub<'_> {
    fn exchanges(
        &self,
        records: Vec<JsonlRecord>,
        limits: ReplayLimits,
        expanded: &mut usize,
    ) -> Result<Vec<(Exchange, Exchange)>, ReplayError> {
        let mut incoming = Leg::default();
        let mut outgoing = Leg::default();
        for record in records {
            let seq = record.seq;
            let wire = record
                .wire
                .as_ref()
                .ok_or_else(|| fail(seq, "missing routed Wire metadata"))?;
            if wire.local_node != self.local || wire.version != PROTOCOL_VERSION {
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
            let frame = expanded_frame(&record, limits, expanded)?;
            let request = record.frame_type == frame_type::ASK;
            frame.validate_payload_flags().map_err(|e| fail(seq, e))?;
            if frame.application_key() != CARRIER_KEY
                || (request && record.path != self.address)
                || frame.header.flags
                    & !(flags::TRACE_CONTEXT | flags::ACTOR_ORIGIN | flags::URGENT | flags::TRACING)
                    != 0
            {
                return Err(fail(seq, "unexpected business frame in routed capture"));
            }
            let from_source = wire.peer_node.as_deref() == Some(self.upstream);
            if (!from_source && wire.peer_node.as_deref() != Some(self.downstream))
                || request != ((record.dir == "rx") == from_source)
                || (request && wire.hop_count != self.hop + u8::from(!from_source))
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
        let mut pairs = Vec::with_capacity(outgoing.complete.len());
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
            pairs.push((src, call));
        }
        if let Some(seq) = original.values().map(|c| c.start).min() {
            return Err(fail(seq, "missing forwarded routed request"));
        }
        Ok(pairs)
    }
}

impl ReplayLog {
    pub(crate) fn load_routed_capture(
        path: &Path,
        limits: ReplayLimits,
        route: &RoutedInput,
        files: &[PathBuf],
        direction: ReplayDirection,
    ) -> Result<Self, ReplayError> {
        let target = parrot_remote::node::node_of_path(&route.address)
            .ok_or_else(|| fail(0, "invalid target address"))?;
        let hubs: Vec<_> = std::iter::once((route.hub.as_str(), path))
            .chain(
                route
                    .next_hubs
                    .iter()
                    .map(|(node, p)| (node.as_str(), p.as_path())),
            )
            .collect();
        let mut nodes = HashSet::from([route.source.as_str(), target]);
        if route.source == target
            || hubs.len() >= usize::from(u8::MAX)
            || hubs.iter().any(|(id, _)| !nodes.insert(id))
        {
            return Err(fail(
                0,
                "expected distinct routed nodes within Wire hop limit",
            ));
        }
        let keys = archive_keys(files, limits)?;
        let mut archive =
            RoutedArchive::new(&route.source, &route.address, keys.iter().map(|key| &**key))
                .map_err(|e| fail(0, e))?;
        let mut remaining = limits;
        let mut expanded = 0;
        let mut selection_bytes = 0;
        let mut edges: Vec<(Exchange, Exchange)> = Vec::new();
        for (index, &(local, input)) in hubs.iter().enumerate() {
            let hub = Hub {
                local,
                upstream: index.checked_sub(1).map_or(&*route.source, |i| hubs[i].0),
                downstream: hubs.get(index + 1).map_or(target, |h| h.0),
                address: &route.address,
                hop: index as u8,
            };
            let (log, bytes) = Self::load_counted(input, remaining, true)?;
            remaining.max_file_bytes -= bytes;
            remaining.max_records -= log.records.len();
            let mut previous: HashMap<_, _> = edges
                .drain(..)
                .map(|(first, last)| (Sha256::digest(&last.request), (first, last)))
                .collect();
            let selected = if route.selective {
                hub.select(log.records, limits, &mut selection_bytes, |digest| {
                    index == 0 || previous.contains_key(digest)
                })?
            } else {
                log.records
            };
            let pairs = hub.exchanges(selected, limits, &mut expanded)?;
            if index == 0 {
                edges = pairs;
                continue;
            }
            // CIDs are link-local. Both observers on the same physical link must
            // agree on its CID and bytes; connection IDs and clocks are local.
            for (received, forwarded) in pairs {
                let (first, sent) = previous
                    .remove(&Sha256::digest(&received.request))
                    .ok_or_else(|| fail(received.start, "missing adjacent Hub transmission"))?;
                if sent.cid != received.cid
                    || sent.wire.scheme != received.wire.scheme
                    || sent.wire.hop_limit != received.wire.hop_limit
                    || sent.request != received.request
                    || sent.reply != received.reply
                {
                    return Err(fail(received.start, "adjacent Hub recordings disagree"));
                }
                edges.push((first, forwarded));
            }
            if !previous.is_empty() {
                return Err(fail(0, "missing adjacent Hub reception"));
            }
        }
        let mut records = Vec::new();
        for (src, call) in edges {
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
