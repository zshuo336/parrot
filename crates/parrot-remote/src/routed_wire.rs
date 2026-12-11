// SPDX-License-Identifier: AGPL-3.0-only
//! Opt-in endpoint-protected ASK and completion TELL over an ordinary native actor route.
//! Each call uses a fresh, authenticated challenge. Routers only see the carrier.
use crate::{
    codec_registry::CodecRegistry,
    error::{decode_err_payload, ErrCode},
    frame::{flags, frame_type, Frame, TELL_COMPLETION_KEY},
    handshake::{caps, HandshakeAckBody, HandshakeBody},
    wire_protection::{KeyGeneration, TrafficKey, WirePair},
    RemoteActorRef, RemoteActorSystem,
};
use bytes::{Bytes, BytesMut};
use parrot_api::{
    address::ActorRef,
    errors::ActorError,
    types::{ActorResult, BoxedActorRef, BoxedFuture, BoxedMessage},
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
mod archive;
pub use archive::RoutedArchive;

pub const CARRIER_KEY: &str = "bin:parrot.RoutedWire#v1";

const HELLO: u8 = 1;
const RECORD: u8 = 2;
const MAX_HELLO: usize = 4096;
const MAX_PENDING: usize = 256;
const CHALLENGE_TTL: Duration = Duration::from_secs(30);

struct Packet(Vec<u8>);
parrot_api::message::inventory::submit! { parrot_api::message::CodecRegistration {
    type_key: CARRIER_KEY, type_id: std::any::TypeId::of::<Packet>(),
    encode: |m| Ok(m.downcast_ref::<Packet>().ok_or("expected Wire carrier")?.0.clone()),
    decode: |bytes| Ok(Box::new(Packet(bytes.to_vec()))),
} }

fn invalid(error: impl fmt::Display) -> ActorError {
    ActorError::MessageHandlingError(error.to_string())
}

fn packet(message: BoxedMessage) -> ActorResult<Vec<u8>> {
    message
        .downcast::<Packet>()
        .map(|p| p.0)
        .map_err(|_| invalid("expected protected Wire carrier"))
}

fn sealed(mut frame: Frame, key: &mut TrafficKey) -> ActorResult<BytesMut> {
    key.seal(&mut frame).map_err(invalid)?;
    let mut buffer = BytesMut::new();
    frame.encode(&mut buffer).map_err(invalid)?;
    Ok(buffer)
}

fn opened(bytes: &[u8], key: &mut TrafficKey) -> ActorResult<Frame> {
    let mut buffer = BytesMut::from(bytes);
    let mut frame = Frame::decode(&mut buffer)
        .map_err(invalid)?
        .ok_or_else(|| invalid("incomplete Wire record"))?;
    if !buffer.is_empty() {
        return Err(invalid("unexpected trailing Wire data"));
    }
    key.open(&mut frame).map_err(invalid)?;
    Ok(frame)
}

/// One protected destination. Obtain it from the same system that owns the route.
pub struct RoutedWireRef {
    local: String,
    route: RemoteActorRef,
    pair: WirePair,
}

impl RemoteActorSystem {
    pub fn routed_wire_ref(
        self: &Arc<Self>,
        path: &str,
        pair: WirePair,
    ) -> ActorResult<RoutedWireRef> {
        let peer = pair.current();
        if crate::actor_path::split(path).map(|p| p.0) != Some(peer.peer.as_str())
            || peer.peer == self.config.node_id
        {
            return Err(invalid(
                "protected route must address the provisioned remote peer",
            ));
        }
        Ok(RoutedWireRef {
            local: self.config.node_id.clone(),
            route: self.remote_ref(path).map_err(invalid)?,
            pair,
        })
    }
}

enum Request<'a> {
    Typed(BoxedMessage),
    Encoded(&'a str, Bytes),
}

impl RoutedWireRef {
    /// The deadline covers both trips. Cancellation after dispatch can leave a processed request.
    pub async fn ask(&self, message: BoxedMessage, timeout: Duration) -> ActorResult<BoxedMessage> {
        let reply = self.call(Request::Typed(message), timeout, false).await?;
        CodecRegistry::global()
            .decode_incoming(&reply.type_key, &reply.payload)
            .map_err(|e| invalid(e.name()))
    }

    /// Wait for successful destination handling without encoding the handler's return value.
    pub async fn deliver_with_ack(
        &self,
        message: BoxedMessage,
        timeout: Duration,
    ) -> ActorResult<()> {
        self.call(Request::Typed(message), timeout, true).await?;
        Ok(())
    }

    /// Send an already encoded application message and return the authenticated reply.
    pub async fn ask_encoded(
        &self,
        key: &str,
        payload: Bytes,
        timeout: Duration,
    ) -> ActorResult<(String, Bytes)> {
        let reply = self
            .call(Request::Encoded(key, payload), timeout, false)
            .await?;
        Ok((reply.type_key, reply.payload))
    }

    /// Send encoded bytes and wait until the destination handler has completed.
    pub async fn deliver_encoded_with_ack(
        &self,
        key: &str,
        payload: Bytes,
        timeout: Duration,
    ) -> ActorResult<()> {
        self.call(Request::Encoded(key, payload), timeout, true)
            .await?;
        Ok(())
    }

    async fn call(
        &self,
        request: Request<'_>,
        timeout: Duration,
        completion: bool,
    ) -> ActorResult<Frame> {
        let path = self.route.path();
        let generation = self.pair.current().for_actor(&path);
        tokio::select! {
            biased;
            _ = generation.retired.cancelled() => Err(invalid("Wire key retired")),
            result = tokio::time::timeout(timeout, self.exchange(&path, &generation, request, completion)) =>
                result.map_err(|_| ActorError::Timeout)?,
        }
    }

    async fn exchange(
        &self,
        path: &str,
        generation: &KeyGeneration,
        request: Request<'_>,
        completion: bool,
    ) -> ActorResult<Frame> {
        let (kind, payload) = match request {
            Request::Typed(message) => {
                let (key, bytes) = CodecRegistry::global()
                    .encode_outgoing(&message)
                    .map_err(|e| invalid(e.name()))?;
                (std::borrow::Cow::Owned(key), Bytes::from(bytes))
            }
            Request::Encoded(key, bytes) => (std::borrow::Cow::Borrowed(key), bytes),
        };
        let mut hello = BytesMut::new();
        HandshakeBody {
            node_id: self.local.clone(),
            capabilities: caps::BIN | caps::TELL_COMPLETION,
            ..Default::default()
        }
        .encode_tlv(&mut hello)
        .map_err(invalid)?;
        generation.sign(&mut hello, &[]).map_err(invalid)?;
        let offer = [&[HELLO][..], &hello].concat();
        let ack = packet(self.route.send(Box::new(Packet(offer))).await?)?;
        let (mut tx, mut rx) = generation
            .traffic(&hello, &ack, &self.local, true)
            .map_err(invalid)?;
        let request = if completion {
            if tx.capabilities & caps::TELL_COMPLETION == 0 {
                return Err(invalid(
                    "protected destination does not support TELL completion",
                ));
            }
            Frame::tell_with_ack(1, path, &kind, payload)
        } else {
            Frame::ask(1, path, &kind, payload, None)
        };
        let data = sealed(request, &mut tx)?;
        let request = [&[RECORD][..], &Sha256::digest(&hello)[..], &data].concat();
        let reply = opened(
            &packet(self.route.send(Box::new(Packet(request))).await?)?,
            &mut rx,
        )?;
        validate_reply(&reply, path, completion)?;
        if reply.header.frame_type == frame_type::REPLY_ERR {
            let (code, reason) = decode_err_payload(&reply.payload).map_err(invalid)?;
            return Err(code.to_actor_error(reason));
        }
        Ok(reply)
    }
}

fn validate_reply(reply: &Frame, path: &str, completion: bool) -> ActorResult<()> {
    if reply.header.correlation_id != 1 || reply.header.flags != 0 {
        return Err(invalid("protected reply identity mismatch"));
    }
    match reply.header.frame_type {
        frame_type::REPLY
            if completion
                && reply.path.is_empty()
                && reply.type_key == TELL_COMPLETION_KEY
                && reply.payload.is_empty()
                && reply.header.seq == 0
                && reply.header.hop_count == 0 =>
        {
            Ok(())
        }
        frame_type::REPLY if !completion && reply.path == path => Ok(()),
        frame_type::REPLY_ERR if reply.path == path => {
            decode_err_payload(&reply.payload).map_err(invalid)?;
            Ok(())
        }
        _ => Err(invalid("expected protected reply")),
    }
}

fn request_payload<'a>(frame: &'a Frame, path: &str, capabilities: u32) -> ActorResult<&'a [u8]> {
    if frame.header.correlation_id != 1 || frame.path != path {
        return Err(invalid("protected request identity mismatch"));
    }
    match (frame.header.frame_type, frame.header.flags) {
        (frame_type::ASK, 0) => frame.borrowed_ask_payload().map_err(invalid),
        (frame_type::TELL, flags::TELL_ACK)
            if frame.header.seq == 0 && capabilities & caps::TELL_COMPLETION != 0 =>
        {
            Ok(&frame.payload)
        }
        _ => Err(invalid("unsupported protected request")),
    }
}

struct Challenge {
    ack: Vec<u8>,
    tx: TrafficKey,
    rx: TrafficKey,
    retired: CancellationToken,
    expires: Instant,
}

/// Register this reference at the configured address in the destination's LocalLookup.
/// All clones share the replay state. Publish only the wrapper at this address.
#[derive(Clone)]
pub struct RoutedWireEndpoint {
    address: Arc<str>,
    target: Arc<dyn ActorRef>,
    pair: WirePair,
    pending: Arc<Mutex<HashMap<[u8; 32], Challenge>>>,
}

impl fmt::Debug for RoutedWireEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RoutedWireEndpoint")
            .field(&self.address)
            .finish()
    }
}

impl RoutedWireEndpoint {
    pub fn new(address: &str, target: Arc<dyn ActorRef>, pair: WirePair) -> ActorResult<Self> {
        let (local, _) = crate::actor_path::split(address)
            .ok_or_else(|| invalid("invalid protected actor address"))?;
        if local == pair.current().peer {
            return Err(invalid("protected endpoints must be distinct"));
        }
        Ok(Self {
            address: address.into(),
            target,
            pair,
            pending: Default::default(),
        })
    }

    fn challenge(&self, hello: &[u8]) -> ActorResult<Vec<u8>> {
        if hello.len() > MAX_HELLO {
            return Err(invalid("protected HELLO exceeds limit"));
        }
        let key = self.pair.current().for_actor(&self.address);
        key.verify_hello(hello).map_err(invalid)?;
        let id: [u8; 32] = Sha256::digest(hello).into();
        let now = Instant::now();
        let mut pending = self.pending.lock().unwrap();
        pending.retain(|_, v| v.expires > now && !v.retired.is_cancelled());
        if let Some(existing) = pending.get(&id) {
            return Ok(existing.ack.clone());
        }
        if pending.len() >= MAX_PENDING {
            return Err(invalid("protected handshake capacity exhausted"));
        }
        let (local, _) = crate::actor_path::split(&self.address).unwrap();
        let offer = HandshakeBody::default();
        let mut ack = BytesMut::new();
        HandshakeAckBody {
            node_id: local.to_owned(),
            realm: None,
            cluster: None,
            direct_addr: None,
            topology_role: offer.topology_role,
            capabilities: caps::BIN | caps::TELL_COMPLETION,
            hop_limit: offer.hop_limit,
            max_frame_len: offer.max_frame_len,
            chosen_codec: "bin".into(),
        }
        .encode_tlv(&mut ack)
        .map_err(invalid)?;
        key.sign(&mut ack, hello).map_err(invalid)?;
        let (tx, rx) = key.traffic(hello, &ack, local, false).map_err(invalid)?;
        pending.insert(
            id,
            Challenge {
                tx,
                rx,
                ack: ack.to_vec(),
                retired: key.retired,
                expires: now + CHALLENGE_TTL,
            },
        );
        Ok(ack.to_vec())
    }

    async fn handle(&self, message: BoxedMessage) -> ActorResult<BoxedMessage> {
        let bytes = packet(message)?;
        let response = match bytes.split_first() {
            Some((&HELLO, hello)) => self.challenge(hello)?,
            Some((&RECORD, body)) if body.len() > 32 => {
                let id: &[u8; 32] = body[..32].try_into().unwrap();
                let (mut challenge, frame) = {
                    let mut pending = self.pending.lock().unwrap();
                    let entry = pending
                        .get_mut(id)
                        .ok_or_else(|| invalid("unknown or consumed Wire challenge"))?;
                    if entry.expires <= Instant::now() || entry.retired.is_cancelled() {
                        pending.remove(id);
                        return Err(invalid("Wire challenge retired"));
                    }
                    let frame = opened(&body[32..], &mut entry.rx)?;
                    (pending.remove(id).unwrap(), frame)
                };
                let registry = CodecRegistry::global();
                let completion = frame.header.frame_type == frame_type::TELL;
                let payload = request_payload(&frame, &self.address, challenge.rx.capabilities)?;
                let result = async {
                    let message = registry
                        .decode_incoming(&frame.type_key, payload)
                        .map_err(|e| invalid(e.name()))?;
                    let value = self.target.send(message).await?;
                    if completion {
                        return Ok(Frame::tell_completed(1));
                    }
                    let (key, data) = registry
                        .encode_outgoing(&value)
                        .map_err(|e| invalid(e.name()))?;
                    Ok(Frame::reply(1, &self.address, &key, data.into()))
                }
                .await;
                let reply = match result {
                    Ok(reply) => reply,
                    Err(e) => {
                        let (code, detail) = ErrCode::from_actor_error(&e);
                        Frame::reply_err(1, &self.address, code, &detail)
                    }
                };
                sealed(reply, &mut challenge.tx)?.to_vec()
            }
            _ => return Err(invalid("invalid routed Wire carrier")),
        };
        Ok(Box::new(Packet(response)))
    }
}

impl ActorRef for RoutedWireEndpoint {
    fn send<'a>(&'a self, msg: BoxedMessage) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(self.handle(msg))
    }
    fn send_with_timeout<'a>(
        &'a self,
        msg: BoxedMessage,
        timeout: Option<Duration>,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            match timeout {
                Some(t) => tokio::time::timeout(t, self.handle(msg))
                    .await
                    .map_err(|_| ActorError::Timeout)?,
                None => self.handle(msg).await,
            }
        })
    }
    fn deliver<'a>(&'a self, _: BoxedMessage) -> BoxedFuture<'a, ActorResult<()>> {
        Box::pin(async { Err(invalid("protected endpoint requires an authenticated call")) })
    }
    fn stop<'a>(&'a self) -> BoxedFuture<'a, ActorResult<()>> {
        Box::pin(async { Err(invalid("protected endpoint delegates business calls only")) })
    }
    fn path(&self) -> String {
        self.address.to_string()
    }
    fn is_alive<'a>(&'a self) -> BoxedFuture<'a, bool> {
        self.target.is_alive()
    }
    fn clone_boxed(&self) -> BoxedActorRef {
        Box::new(self.clone())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
