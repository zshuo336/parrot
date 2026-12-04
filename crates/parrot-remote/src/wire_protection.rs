// SPDX-License-Identifier: AGPL-3.0-only
//! Authenticated reading of the Python direct Wire protection v1 profile.
use crate::frame::{flags, Frame, MAX_FRAME_LEN};
use crate::handshake::{HandshakeAckBody, HandshakeBody};
use bytes::BytesMut;
use ring::{aead, hkdf, hmac};
use sha2::{Digest, Sha256};

const DOMAIN: &[u8] = b"Parrot Wire direct AEAD v1\0";
const EXTENSION: [u8; 4] = [21, 65, 0, 1];

struct TrafficMaterial;
impl hkdf::KeyType for TrafficMaterial {
    fn len(&self) -> usize {
        64
    }
}

/// Holds independent ordered readers for both directions of a verified transcript.
pub struct ProtectedStream {
    request: Reader,
    response: Reader,
    pub transcript_id: [u8; 32],
    frame_limit: u32,
}

struct Reader {
    key: aead::LessSafeKey,
    records: u64,
    bytes: u64,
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
        verify(secret, b"hello", &[], hello)?;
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
        let reader = |key: &[u8]| -> Result<Reader, &'static str> {
            let key = aead::UnboundKey::new(&aead::AES_256_GCM, key)
                .map_err(|_| "invalid Wire traffic key")?;
            Ok(Reader {
                key: aead::LessSafeKey::new(key),
                records: 0,
                bytes: 0,
            })
        };
        Ok(Self {
            request: reader(&keys[..32])?,
            response: reader(&keys[32..])?,
            transcript_id,
            frame_limit: offer
                .max_frame_len
                .min(accepted.max_frame_len)
                .min(MAX_FRAME_LEN),
        })
    }

    /// Authenticate a complete frame, preserving its ciphertext and the counter on failure.
    pub fn open(&mut self, from_dialer: bool, frame: &mut Frame) -> Result<(), &'static str> {
        if frame.header.flags & flags::APP_ENCRYPTED == 0 {
            return Err("expected a protected Wire frame");
        }
        let size = frame
            .validate_size(self.frame_limit)
            .map_err(|_| "protected frame exceeds limit")?;
        let reader = if from_dialer {
            &mut self.request
        } else {
            &mut self.response
        };
        let charged = reader.bytes + u64::from(size);
        if reader.records >= 1 << 24 || charged > 1 << 34 {
            return Err("protected Wire session limit exceeded");
        }
        let mut header = frame.clone();
        header.payload = Default::default();
        let mut aad = BytesMut::new();
        header
            .encode(&mut aad)
            .map_err(|_| "invalid protected frame header")?;
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&reader.records.to_be_bytes());
        let mut buf = frame.payload.to_vec();
        let size = reader
            .key
            .open_in_place(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(&aad[4..]),
                &mut buf,
            )
            .map_err(|_| "protected Wire frame authentication failed")?
            .len();
        buf.truncate(size);
        frame.payload = buf.into();
        frame.header.flags &= !flags::APP_ENCRYPTED;
        reader.records += 1;
        reader.bytes = charged;
        Ok(())
    }
}
