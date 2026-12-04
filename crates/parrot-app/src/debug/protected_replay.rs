// SPDX-License-Identifier: AGPL-3.0-only
use super::{hex_encode, open_regular, ReplayError, ReplayLimits, ReplayLog};
use parrot_remote::frame::{frame_type, PROTOCOL_VERSION};
use parrot_remote::wire_protection::ProtectedStream;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

enum Session {
    Hello {
        tx: bool,
        cid: u64,
        seq: u64,
        body: bytes::Bytes,
    },
    Open {
        hello_tx: bool,
        stream: Box<ProtectedStream>,
    },
}

pub(super) fn archive_keys(
    key_files: &[PathBuf],
    limits: ReplayLimits,
) -> Result<Vec<Zeroizing<[u8; 32]>>, ReplayError> {
    let key_limits = ReplayLimits {
        max_file_bytes: 32,
        ..limits
    };
    let mut keys = Vec::with_capacity(key_files.len());
    for path in key_files {
        let mut file = open_regular(path, false, key_limits)?;
        let mut key = Zeroizing::new([0; 32]);
        file.read_exact(&mut key[..]).map_err(super::io)?;
        if file.read(&mut [0; 1]).map_err(super::io)? != 0 {
            return Err(super::io("protected Wire key requires exactly 32 bytes"));
        }
        keys.push(key);
    }
    Ok(keys)
}

impl ReplayLog {
    /// Authenticate both directions before returning any plaintext to the local replay host.
    pub(crate) fn load_protected_capture(
        path: &Path,
        limits: ReplayLimits,
        local: &str,
        peer: &str,
        key_files: &[PathBuf],
    ) -> Result<Self, ReplayError> {
        let mut log = Self::load_capture_with_limits(path, limits)?;
        let keys = archive_keys(key_files, limits)?;
        let fail = |seq, reason: &str| ReplayError::Delivery {
            seq,
            completed: 0,
            reason: reason.into(),
        };
        let mut sessions = HashMap::new();
        let mut transcripts = HashSet::new();
        for record in &mut log.records {
            let error = |reason| fail(record.seq, reason);
            let mut frame = record.frame(limits)?;
            let wire = record
                .wire
                .as_mut()
                .ok_or_else(|| error("missing Wire metadata"))?;
            if wire.local_node != local || wire.peer_node.as_deref().is_some_and(|n| n != peer) {
                return Err(error("protected Wire capture identity mismatch"));
            }
            let tx = record.dir == "tx";
            let conn = wire.connection;
            if matches!(
                record.frame_type,
                frame_type::HANDSHAKE | frame_type::HANDSHAKE_ACK
            ) && (wire.version != PROTOCOL_VERSION
                || wire.flags != 0
                || wire.wire_seq != 0
                || wire.hop_count != 0
                || wire.hop_limit == 0
                || !record.path.is_empty()
                || !matches!(record.type_key.as_str(), "" | "__handshake__"))
            {
                return Err(error("invalid protected handshake frame header"));
            }
            match record.frame_type {
                frame_type::HANDSHAKE => {
                    if sessions
                        .insert(
                            conn,
                            Session::Hello {
                                tx,
                                seq: record.seq,
                                cid: record.cid,
                                body: frame.payload,
                            },
                        )
                        .is_some()
                    {
                        return Err(error("duplicate protected HELLO on connection"));
                    }
                }
                frame_type::HANDSHAKE_ACK => {
                    let Some(Session::Hello {
                        tx: hello_tx,
                        body,
                        cid,
                        ..
                    }) = sessions.remove(&conn)
                    else {
                        return Err(error("protected ACK without pending HELLO"));
                    };
                    if hello_tx == tx || record.cid != cid {
                        return Err(error("protected ACK direction or correlation mismatch"));
                    }
                    let (dialer, acceptor) = if hello_tx {
                        (local, peer)
                    } else {
                        (peer, local)
                    };
                    let stream = ProtectedStream::from_keyring(
                        keys.iter().map(|key| &**key),
                        &body,
                        &frame.payload,
                        dialer,
                        acceptor,
                    )
                    .map_err(error)?;
                    if !transcripts.insert(stream.transcript_id) {
                        return Err(error("duplicate protected Wire transcript"));
                    }
                    sessions.insert(
                        conn,
                        Session::Open {
                            hello_tx,
                            stream: Box::new(stream),
                        },
                    );
                }
                _ => {
                    let Some(Session::Open { hello_tx, stream }) = sessions.get_mut(&conn) else {
                        return Err(error("protected frame before authenticated handshake"));
                    };
                    stream.open(tx == *hello_tx, &mut frame).map_err(error)?;
                    wire.flags = frame.header.flags;
                    record.payload_hex = hex_encode(&frame.payload);
                }
            }
        }
        if let Some(seq) = sessions
            .values()
            .filter_map(|s| match s {
                Session::Hello { seq, .. } => Some(*seq),
                _ => None,
            })
            .min()
        {
            return Err(fail(seq, "missing protected handshake ACK"));
        }
        if transcripts.is_empty() {
            return Err(fail(0, "missing protected handshake"));
        }
        Ok(log)
    }
}
