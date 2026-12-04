// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use crate::wire_protection::{actor_key, ProtectedStream};
use zeroize::Zeroizing;

/// Authenticate completed carrier exchanges in request order for one actor address.
pub struct RoutedArchive {
    source: String,
    address: String,
    keys: Vec<Zeroizing<[u8; 32]>>,
    pending: HashMap<[u8; 32], ProtectedStream>,
}

impl RoutedArchive {
    pub fn new<'a>(
        source: &str,
        address: &str,
        keys: impl IntoIterator<Item = &'a [u8; 32]>,
    ) -> ActorResult<Self> {
        let (target, _) = crate::actor_path::split(address)
            .ok_or_else(|| invalid("invalid routed Wire address"))?;
        parrot_config::endpoint::validate_node_id(source).map_err(invalid)?;
        if target == source {
            return Err(invalid("routed Wire endpoints must be distinct"));
        }
        let keys: Vec<_> = keys
            .into_iter()
            .take(9)
            .map(|key| actor_key(key, address))
            .collect();
        if !(1..=8).contains(&keys.len()) {
            return Err(invalid("expected one to eight authorized Wire keys"));
        }
        Ok(Self {
            source: source.into(),
            address: address.into(),
            keys,
            pending: HashMap::new(),
        })
    }

    /// A successful handshake opens a single-use challenge. The caller must reject
    /// duplicate carrier requests across the archive and authenticate both relay legs.
    pub fn exchange(&mut self, request: &[u8], reply: &[u8]) -> ActorResult<Option<Frame>> {
        match request.split_first() {
            Some((&HELLO, hello)) if hello.len() <= MAX_HELLO && reply.len() <= MAX_HELLO => {
                let target = crate::actor_path::split(&self.address).unwrap().0;
                let stream = ProtectedStream::from_keyring(
                    self.keys.iter().map(|key| &**key),
                    hello,
                    reply,
                    &self.source,
                    target,
                )
                .map_err(invalid)?;
                let id: [u8; 32] = Sha256::digest(hello).into();
                if self.pending.contains_key(&id) {
                    return Err(invalid("duplicate routed Wire challenge"));
                }
                if self.pending.len() >= MAX_PENDING {
                    return Err(invalid("protected handshake capacity exhausted"));
                }
                self.pending.insert(id, stream);
                Ok(None)
            }
            Some((&RECORD, body)) if body.len() > 32 => {
                let id: &[u8; 32] = body[..32].try_into().unwrap();
                let mut stream = self
                    .pending
                    .remove(id)
                    .ok_or_else(|| invalid("unknown or consumed routed Wire challenge"))?;
                let frame = opened(&body[32..], &mut stream.request)?;
                request_payload(&frame, &self.address, stream.request.capabilities)?;
                let reply = opened(reply, &mut stream.response)?;
                validate_reply(
                    &reply,
                    &self.address,
                    frame.header.frame_type == frame_type::TELL,
                )?;
                Ok(Some(frame))
            }
            _ => Err(invalid("invalid routed Wire carrier")),
        }
    }

    pub fn finish(self) -> ActorResult<()> {
        if self.pending.is_empty() {
            Ok(())
        } else {
            Err(invalid("incomplete routed Wire exchange"))
        }
    }
}
