// SPDX-License-Identifier: AGPL-3.0-only
//! OTP {packet,4} port. Stdout is reserved for replies and commit notifications.
use bytes::{Buf, BytesMut};
use futures::StreamExt;
use parrot_api::{
    address::ActorRef,
    trace::{in_scope, TraceContext},
};
use parrot_remote::{
    durable::{DurableOutbox, OutboxConfig, OutboxError, OutboxHandle},
    frame::{decode_trace_parent, TRACE_CONTEXT_BYTES},
    tls::TlsConfig,
    LocalLookup, NodeAddr, RemoteActorSystem, RemoteConfig,
};
use std::{
    io::{self, Write},
    path::Path,
    sync::Arc,
};
use tokio_util::codec::LengthDelimitedCodec;

const MAX_PACKET: usize = (16 << 20) + 9;
struct NoActors;
#[async_trait::async_trait]
impl LocalLookup for NoActors {
    async fn lookup(&self, _: &str) -> Option<Box<dyn ActorRef>> {
        None
    }
}

fn code(e: OutboxError) -> i8 {
    match e {
        OutboxError::Invalid(_) => -1,
        OutboxError::Closed => -2,
        OutboxError::Capacity => -4,
        OutboxError::Rejected(_) => -5,
        OutboxError::Storage(_) => -6,
        OutboxError::Worker(_) => -7,
    }
}

async fn open() -> Result<(Arc<RemoteActorSystem>, DurableOutbox), i8> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [directory, source, peer, path, session, tls] = args.as_slice() else {
        return Err(-1);
    };
    let peer: NodeAddr = peer.to_str().ok_or(-1)?.parse().map_err(|_| -1)?;
    if peer.scheme != "tcp" || !peer.identity_is_explicit {
        return Err(-1);
    }
    let tls = Path::new(tls);
    let tls = TlsConfig::from_file_paths(
        &tls.join("cert.pem"),
        &tls.join("key.pem"),
        &tls.join("ca.pem"),
    )
    .map_err(|_| -1)?;
    let config = RemoteConfig::tcp(source.to_str().ok_or(-1)?, None).with_mtls(tls, []);
    let path = path.to_str().ok_or(-1)?;
    let session = session.to_str().ok_or(-1)?;
    let system = RemoteActorSystem::new(config, Arc::new(NoActors)).map_err(|_| -1)?;
    system.start().await.map_err(|_| -7)?;
    let config = OutboxConfig {
        transactional: true,
        idempotent_submissions: true,
        ..Default::default()
    };
    match DurableOutbox::open(Path::new(directory), &system, peer, path, session, config).await {
        Ok(outbox) => Ok((system, outbox)),
        Err(e) => {
            let _ = system.shutdown().await;
            Err(code(e))
        }
    }
}

fn reply(tag: u8, rc: i8, values: &[u64]) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(&((2 + 8 * values.len()) as u32).to_be_bytes())?;
    out.write_all(&[tag, rc as u8])?;
    for value in values {
        out.write_all(&value.to_be_bytes())?;
    }
    out.flush()
}

async fn submit(handle: &OutboxHandle, mut data: BytesMut, traced: bool) -> Result<u64, i8> {
    let parent = if traced {
        let parent = decode_trace_parent(&data).map_err(|_| -1)?;
        data.advance(TRACE_CONTEXT_BYTES);
        Some(TraceContext::remote_parent(parent))
    } else {
        None
    };
    if data.len() < 8 {
        return Err(-1);
    }
    let id_len = data.get_u32() as usize;
    let key_len = data.get_u32() as usize;
    let id = data.get(..id_len).ok_or(-1)?;
    let rest = &data[id_len..];
    let key = rest.get(..key_len).ok_or(-1)?;
    let id = std::str::from_utf8(id).map_err(|_| -1)?;
    let key = std::str::from_utf8(key).map_err(|_| -1)?;
    in_scope(parent, || {
        handle.enqueue_idempotent(id, key, &rest[key_len..])
    })
    .await
    .map_err(code)
}

async fn serve(handle: OutboxHandle) -> io::Result<()> {
    let mut input = LengthDelimitedCodec::builder()
        .max_frame_length(MAX_PACKET)
        .new_read(tokio::io::stdin());
    let mut reported = 0;
    let mut terminal_reported = false;
    loop {
        let status = handle.status();
        let rc = status.terminal_error.clone().map(code).unwrap_or(0);
        if status.last_acked > reported || (status.closed && !terminal_reported) {
            reported = status.last_acked;
            terminal_reported = status.closed;
            reply(
                4,
                if status.closed && rc == 0 { -2 } else { rc },
                &[reported],
            )?;
        }
        let mut packet = tokio::select! {
            packet = input.next() => match packet.transpose()? {
                Some(packet) if !packet.is_empty() => packet,
                _ => return Ok(()),
            },
            _ = handle.wait_acked(reported.saturating_add(1)), if !status.closed && reported < status.last_enqueued => continue,
        };
        match packet.get_u8() {
            1 if packet.is_empty() => {
                let s = handle.status();
                let rc = s
                    .terminal_error
                    .map(code)
                    .unwrap_or(if s.closed { -2 } else { 0 });
                reply(1, rc, &[s.last_enqueued, s.last_acked])?;
            }
            tag @ (2 | 5) => match submit(&handle, packet, tag == 5).await {
                Ok(seq) => reply(tag, 0, &[seq])?,
                Err(rc) => reply(tag, rc, &[])?,
            },
            3 if packet.is_empty() => return Ok(()),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unknown outbox command",
                ))
            }
        }
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() -> io::Result<()> {
    let (system, mut outbox) = match open().await {
        Ok(pair) => pair,
        Err(rc) => return reply(0, rc, &[]),
    };
    if std::env::var("PARROT_ERL_OUTBOX_CAPABILITIES").as_deref() == Ok("1") {
        reply(0, 0, &[1])?; // Bit 0: command 5 accepts a Wire v1 parent.
    } else {
        reply(0, 0, &[])?;
    }
    let result = serve(outbox.handle()).await;
    let closed = outbox.close().await.map_err(code);
    let stopped = system.shutdown().await.map_err(|_| -7);
    result?;
    reply(3, closed.and(stopped).err().unwrap_or(0), &[])
}
