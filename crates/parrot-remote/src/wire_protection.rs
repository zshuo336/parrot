// SPDX-License-Identifier: AGPL-3.0-only
//! Pairwise authenticated Wire v1 sessions for direct endpoints and local replay.
use crate::frame::{flags, Frame, MAX_FRAME_LEN};
use crate::handshake::{HandshakeAckBody, HandshakeBody};
use bytes::BytesMut;
use ring::{
    aead, hkdf, hmac,
    rand::{SecureRandom, SystemRandom},
};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

const DOMAIN: &[u8] = b"Parrot Wire direct AEAD v1\0";
const EXTENSION: [u8; 4] = [21, 65, 0, 1];
pub(crate) const TAG_BYTES: u32 = 16;

/// One operator-provisioned peer. This adds no mTLS or administrative grants.
#[derive(Clone)]
pub struct WirePair {
    inner: Arc<PairState>,
}

struct PairState {
    file: PathBuf,
    reload: tokio::sync::Mutex<()>,
    active: RwLock<Arc<KeyGeneration>>,
}

pub(crate) struct KeyGeneration {
    pub(crate) peer: String,
    secret: Zeroizing<[u8; 32]>,
    pub(crate) retired: CancellationToken,
}

impl WirePair {
    pub fn from_file(peer: String, path: &Path) -> std::io::Result<Self> {
        parrot_config::endpoint::validate_node_id(&peer)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let file = std::path::absolute(path)?;
        let secret = Self::read_secret(&file)?;
        Ok(Self {
            inner: Arc::new(PairState {
                file,
                reload: Default::default(),
                active: RwLock::new(Arc::new(KeyGeneration {
                    peer,
                    secret,
                    retired: CancellationToken::new(),
                })),
            }),
        })
    }

    pub(crate) fn current(&self) -> Arc<KeyGeneration> {
        self.inner.active.read().unwrap().clone()
    }

    /// Reload the provisioned file and retire sessions using the replaced key.
    /// A failed read or identical key keeps existing sessions live.
    pub async fn reload(&self) -> std::io::Result<bool> {
        let _reload = self.inner.reload.lock().await;
        let path = self.inner.file.clone();
        let next = tokio::task::spawn_blocking(move || Self::read_secret(&path)).await??;
        let old = {
            let mut active = self.inner.active.write().unwrap();
            if Sha256::digest(&active.secret[..]) == Sha256::digest(&next[..]) {
                return Ok(false);
            }
            let replacement = KeyGeneration {
                peer: active.peer.clone(),
                secret: next,
                retired: CancellationToken::new(),
            };
            std::mem::replace(&mut *active, Arc::new(replacement))
        };
        old.retired.cancel();
        Ok(true)
    }

    fn read_secret(path: &Path) -> std::io::Result<Zeroizing<[u8; 32]>> {
        use std::io::{Error, ErrorKind::InvalidInput};
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
        }
        let mut file = options.open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() != 32 {
            return Err(Error::new(
                InvalidInput,
                "Wire key requires a regular 32-byte file",
            ));
        }
        let mut key = Zeroizing::new([0; 32]);
        file.read_exact(&mut key[..])?;
        if file.read(&mut [0; 1])? != 0 {
            return Err(Error::new(InvalidInput, "invalid Wire key length"));
        }
        Ok(key)
    }
}

/// Separate routed actor traffic from direct Wire and bind both ends to one address.
pub(crate) fn actor_key(secret: &[u8; 32], path: &str) -> Zeroizing<[u8; 32]> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    let mut derive = hmac::Context::with_key(&key);
    derive.update(b"Parrot Wire routed actor v1\0");
    derive.update(path.as_bytes());
    let mut secret = Zeroizing::new([0; 32]);
    secret.copy_from_slice(derive.sign().as_ref());
    secret
}

impl KeyGeneration {
    pub(crate) fn for_actor(&self, path: &str) -> Self {
        Self {
            peer: self.peer.clone(),
            secret: actor_key(&self.secret, path),
            retired: self.retired.clone(),
        }
    }

    pub(crate) fn sign(&self, body: &mut BytesMut, hello: &[u8]) -> Result<(), &'static str> {
        let mut random = [0; 32];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| "Wire handshake randomness unavailable")?;
        body.extend_from_slice(&EXTENSION);
        body.extend_from_slice(&random);
        let role: &[u8] = if hello.is_empty() { b"hello" } else { b"ack" };
        let key = hmac::Key::new(hmac::HMAC_SHA256, &self.secret[..]);
        let mut mac = hmac::Context::with_key(&key);
        for part in [DOMAIN, role, &Sha256::digest(hello), &body[..]] {
            mac.update(part);
        }
        body.extend_from_slice(mac.sign().as_ref());
        Ok(())
    }

    pub(crate) fn verify_hello(&self, body: &[u8]) -> Result<(), &'static str> {
        verify(&self.secret, b"hello", &[], body)
    }

    pub(crate) fn traffic(
        &self,
        hello: &[u8],
        ack: &[u8],
        local: &str,
        dialer: bool,
    ) -> Result<(TrafficKey, TrafficKey), &'static str> {
        let (initiator, listener) = if dialer {
            (local, self.peer.as_str())
        } else {
            (self.peer.as_str(), local)
        };
        let stream =
            ProtectedStream::from_handshake(&self.secret, hello, ack, initiator, listener)?;
        Ok(if dialer {
            (stream.request, stream.response)
        } else {
            (stream.response, stream.request)
        })
    }
}

struct TrafficMaterial;
impl hkdf::KeyType for TrafficMaterial {
    fn len(&self) -> usize {
        64
    }
}

/// Holds independent ordered readers for both directions of a verified transcript.
pub struct ProtectedStream {
    pub(crate) request: TrafficKey,
    pub(crate) response: TrafficKey,
    pub transcript_id: [u8; 32],
}

pub(crate) struct TrafficKey {
    key: aead::LessSafeKey,
    records: u64,
    bytes: u64,
    frame_limit: u32,
    pub(crate) capabilities: u32,
}

fn verify(secret: &[u8; 32], role: &[u8], hello: &[u8], body: &[u8]) -> Result<(), &'static str> {
    if body.len() < 68 || body[body.len() - 68..body.len() - 64] != EXTENSION {
        return Err("missing Wire protection extension");
    }
    let (prefix, mac) = body.split_at(body.len() - 32);
    let signed = [DOMAIN, role, Sha256::digest(hello).as_slice(), prefix].concat();
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    hmac::verify(&key, &signed, mac).map_err(|_| "Wire handshake authentication failed")
}

impl ProtectedStream {
    pub fn from_handshake(
        secret: &[u8; 32],
        hello: &[u8],
        ack: &[u8],
        dialer: &str,
        acceptor: &str,
    ) -> Result<Self, &'static str> {
        Self::from_keyring(std::iter::once(secret), hello, ack, dialer, acceptor)
    }

    /// Find the authorized key for one recorded session by its authenticated HELLO.
    pub fn from_keyring<'a>(
        keys: impl IntoIterator<Item = &'a [u8; 32]>,
        hello: &[u8],
        ack: &[u8],
        dialer: &str,
        acceptor: &str,
    ) -> Result<Self, &'static str> {
        let mut reason = "no authorized Wire key";
        let secret = keys
            .into_iter()
            .find(|secret| match verify(secret, b"hello", &[], hello) {
                Ok(()) => true,
                Err(error) => {
                    reason = error;
                    false
                }
            })
            .ok_or(reason)?;
        verify(secret, b"ack", hello, ack)?;
        let offer = HandshakeBody::decode_tlv(&hello[..hello.len() - 68])
            .map_err(|_| "invalid protected HELLO")?;
        let accepted = HandshakeAckBody::decode_tlv(&ack[..ack.len() - 68])
            .map_err(|_| "invalid protected ACK")?;
        if offer.node_id != dialer || accepted.node_id != acceptor || dialer == acceptor {
            return Err("protected Wire endpoint identity mismatch");
        }
        let transcript_id: [u8; 32] = Sha256::new()
            .chain_update(Sha256::digest(hello))
            .chain_update(Sha256::digest(ack))
            .finalize()
            .into();
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &transcript_id).extract(secret);
        let mut keys = zeroize::Zeroizing::new([0u8; 64]);
        prk.expand(&[DOMAIN, b"traffic"], TrafficMaterial)
            .and_then(|k| k.fill(keys.as_mut()))
            .map_err(|_| "Wire traffic key derivation failed")?;
        let reader = |key: &[u8]| -> Result<TrafficKey, &'static str> {
            let key = aead::UnboundKey::new(&aead::AES_256_GCM, key)
                .map_err(|_| "invalid Wire traffic key")?;
            Ok(TrafficKey {
                capabilities: offer.capabilities & accepted.capabilities,
                key: aead::LessSafeKey::new(key),
                records: 0,
                bytes: 0,
                frame_limit: offer
                    .max_frame_len
                    .min(accepted.max_frame_len)
                    .min(MAX_FRAME_LEN),
            })
        };
        Ok(Self {
            request: reader(&keys[..32])?,
            response: reader(&keys[32..])?,
            transcript_id,
        })
    }

    /// Authenticate a complete frame, preserving its ciphertext and the counter on failure.
    pub fn open(&mut self, from_dialer: bool, frame: &mut Frame) -> Result<(), &'static str> {
        let reader = if from_dialer {
            &mut self.request
        } else {
            &mut self.response
        };
        reader.open(frame)
    }
}

impl TrafficKey {
    fn apply(&mut self, frame: &mut Frame, seal: bool) -> Result<(), &'static str> {
        let size = frame
            .validate_size(self.frame_limit)
            .map_err(|_| "protected frame exceeds limit")?
            + if seal { TAG_BYTES } else { 0 };
        if size > self.frame_limit {
            return Err("protected frame exceeds limit");
        }
        let charged = self.bytes + u64::from(size);
        if self.records >= 1 << 24 || charged > 1 << 34 {
            return Err("protected Wire session limit exceeded");
        }
        let mut header = frame.clone();
        header.header.flags |= flags::APP_ENCRYPTED;
        header.payload = Default::default();
        let mut aad = BytesMut::new();
        header
            .encode(&mut aad)
            .map_err(|_| "invalid protected frame header")?;
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&self.records.to_be_bytes());
        let nonce = aead::Nonce::assume_unique_for_key(nonce);
        let aad = aead::Aad::from(&aad[4..]);
        let mut buf = frame.payload.to_vec();
        if seal {
            self.key
                .seal_in_place_append_tag(nonce, aad, &mut buf)
                .map_err(|_| "Wire frame sealing failed")?;
            frame.header.flags |= flags::APP_ENCRYPTED;
            frame.header.frame_len = size;
        } else {
            let len = self
                .key
                .open_in_place(nonce, aad, &mut buf)
                .map_err(|_| "protected Wire frame authentication failed")?
                .len();
            buf.truncate(len);
            frame.header.flags &= !flags::APP_ENCRYPTED;
            frame.header.frame_len = size - TAG_BYTES;
        }
        frame.payload = buf.into();
        self.records += 1;
        self.bytes = charged;
        Ok(())
    }
    pub(crate) fn open(&mut self, frame: &mut Frame) -> Result<(), &'static str> {
        if frame.header.flags & flags::APP_ENCRYPTED == 0 {
            return Err("expected a protected Wire frame");
        }
        self.apply(frame, false)
    }
    pub(crate) fn seal(&mut self, frame: &mut Frame) -> Result<(), &'static str> {
        if frame.header.flags & flags::APP_ENCRYPTED != 0 {
            return Err("frame already protected");
        }
        self.apply(frame, true)
    }
}
