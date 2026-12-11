// SPDX-License-Identifier: AGPL-3.0-only
//! OTP {packet,4} endpoint for Erlang business transitions on a transactional inbox.
use bytes::{Buf, Bytes};
use futures::StreamExt;
use parrot_api::{
    address::ActorRef,
    trace::{TraceContext, TraceParent},
};
use parrot_config::actor_acl::ActorAcl;
use parrot_remote::{
    durable::{DurableReceiver, InboxError, InboxHandle, InboxLimits, TransactionalInbox},
    tls::TlsConfig,
    LocalLookup, RemoteActorSystem, RemoteConfig,
};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    io::{self, Write},
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::codec::LengthDelimitedCodec;

#[derive(Deserialize)]
struct Config {
    directory: PathBuf,
    node: String,
    bind: SocketAddr,
    path: String,
    tls: PathBuf,
    grants: BTreeSet<String>,
    max_state: usize,
    #[serde(default)]
    trace_context_v1: bool,
}
struct Actor {
    path: String,
    inbox: Arc<InboxHandle>,
}
#[async_trait::async_trait]
impl LocalLookup for Actor {
    async fn lookup(&self, _: &str) -> Option<Box<dyn ActorRef>> {
        None
    }
    fn durable_receiver(&self, path: &str) -> Option<Arc<dyn DurableReceiver>> {
        (self.path == path).then(|| self.inbox.clone() as Arc<dyn DurableReceiver>)
    }
}
fn code(error: InboxError) -> i8 {
    match error {
        InboxError::Invalid(_) | InboxError::Gap { .. } => -1,
        InboxError::Closed => -2,
        InboxError::Capacity => -4,
        InboxError::Business(_) => -5,
        InboxError::Storage(_) => -6,
        InboxError::Panicked => -7,
    }
}
struct Transition {
    state: Bytes,
    envelope: Bytes,
    transaction: Option<TraceParent>,
    reply: oneshot::Sender<Result<Bytes, String>>,
}
type Endpoint = (TransactionalInbox, Arc<RemoteActorSystem>, u16);
async fn open(
    config: Config,
    initial: Bytes,
    calls: mpsc::Sender<Transition>,
) -> Result<Endpoint, i8> {
    if config.grants.is_empty()
        || config.grants.len() > 4096
        || !(1..=InboxLimits::default().max_state_bytes).contains(&config.max_state)
    {
        return Err(-1);
    }
    let acl = ActorAcl([(config.path.clone(), config.grants)].into());
    acl.validate().map_err(|_| -1)?;
    let tls = TlsConfig::from_file_paths(
        &config.tls.join("cert.pem"),
        &config.tls.join("key.pem"),
        &config.tls.join("ca.pem"),
    )
    .map_err(|_| -1)?;
    let mut network = RemoteConfig::tcp(&config.node, Some(config.bind)).with_mtls(tls, []);
    network.actor_acl = Some(acl);
    let inbox = TransactionalInbox::open(
        config.directory,
        &config.node,
        &config.path,
        initial,
        InboxLimits {
            max_state_bytes: config.max_state,
            ..Default::default()
        },
        move |state, message| {
            let (reply, response) = oneshot::channel();
            calls
                .blocking_send(Transition {
                    state: Bytes::copy_from_slice(state),
                    envelope: message.encode()?,
                    transaction: if config.trace_context_v1 {
                        TraceContext::current().map(|ctx| ctx.as_parent())
                    } else {
                        None
                    },
                    reply,
                })
                .map_err(|_| "Erlang inbox closed")?;
            response
                .blocking_recv()
                .map_err(|_| "Erlang transition interrupted")?
        },
    )
    .await
    .map_err(code)?;
    let system = RemoteActorSystem::new(
        network,
        Arc::new(Actor {
            path: config.path,
            inbox: Arc::new(inbox.handle()),
        }),
    )
    .map_err(|_| -1)?;
    system.start().await.map_err(|_| -7)?;
    let port = system.local_addr().ok_or(-7)?.port();
    Ok((inbox, system, port))
}
fn send(tag: u8, rc: i8, fields: &[&[u8]]) -> io::Result<()> {
    let len = 2 + fields.iter().map(|s| s.len()).sum::<usize>();
    let mut output = io::stdout().lock();
    output.write_all(&(len as u32).to_be_bytes())?;
    output.write_all(&[tag, rc as u8])?;
    for field in fields {
        output.write_all(field)?;
    }
    output.flush()
}
type Input = tokio_util::codec::FramedRead<tokio::io::Stdin, LengthDelimitedCodec>;
async fn process(
    input: &mut Input,
    mut ready: oneshot::Receiver<Result<(InboxHandle, u16), i8>>,
    mut calls: mpsc::Receiver<Transition>,
    limit: usize,
) -> io::Result<bool> {
    let mut handle: Option<InboxHandle> = None;
    let mut waiting: Option<oneshot::Sender<Result<Bytes, String>>> = None;
    loop {
        tokio::select! {
            opened = &mut ready, if handle.is_none() => match opened.unwrap_or(Err(-7)) {
                Ok((inbox,port)) => { send(0,0,&[&port.to_be_bytes()])?; handle = Some(inbox); }
                Err(rc) => { send(0,rc,&[])?; return Ok(false); }
            },
            Some(call) = calls.recv(), if waiting.is_none() => {
                let size = (call.state.len() as u32).to_be_bytes();
                if let Some(parent) = call.transaction {
                    send(5,0,&[&[1], &parent.trace_id(), &parent.span_id(), &size, &call.state, &call.envelope])?;
                } else {
                    send(4,0,&[&size, &call.state, &call.envelope])?;
                }
                waiting = Some(call.reply);
            }
            frame = input.next() => {
                let Some(mut packet) = frame.transpose()? else { return Ok(false) };
                if packet.is_empty() { break; }
                match packet.get_u8() {
                    1 if packet.is_empty() => {
                        if let Some(handle) = &handle {
                            let view = handle.snapshot();
                            send(1,view.terminal_error.map(code).unwrap_or(0),&[&view.revision.to_be_bytes(),&view.state])?;
                        } else { send(1,-2,&[])?; }
                    }
                    2 if packet.is_empty() => return Ok(true),
                    3 if !packet.is_empty() => {
                        let Some(reply) = waiting.take() else { break };
                        let result = match packet.get_u8() {
                            0 if packet.len() <= limit => Ok(packet.freeze()),
                            _ => Err("Erlang transition failed".to_owned()),
                        };
                        let _ = reply.send(result);
                    }
                    _ => break,
                }
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid inbox packet",
    ))
}
#[tokio::main(worker_threads = 2)]
async fn main() -> io::Result<()> {
    let mut input = LengthDelimitedCodec::builder()
        .max_frame_length(8 << 20)
        .new_read(tokio::io::stdin());
    let Some(mut first) = input.next().await.transpose()? else {
        return Ok(());
    };
    if first.len() < 4 {
        return send(0, -1, &[]);
    }
    let size = first.get_u32() as usize;
    if size > first.len() {
        return send(0, -1, &[]);
    }
    let Ok(config) = serde_json::from_slice::<Config>(&first.split_to(size)) else {
        return send(0, -1, &[]);
    };
    let limit = config.max_state;
    let (calls, requests) = mpsc::channel(1);
    let (ready, opened) = oneshot::channel();
    let (stop, stopping) = oneshot::channel::<()>();
    let service = tokio::spawn(async move {
        match open(config, first.freeze(), calls).await {
            Ok((mut inbox, system, port)) => {
                let _ = ready.send(Ok((inbox.handle(), port)));
                let _ = stopping.await;
                let stopped = system.shutdown().await.map_err(|_| -7);
                inbox.close().await.map_err(code).and(stopped)
            }
            Err(rc) => {
                let _ = ready.send(Err(rc));
                Err(rc)
            }
        }
    });
    // Dropping the callback channel and pending reply releases even a startup replay.
    let result = process(&mut input, opened, requests, limit).await;
    drop(stop);
    let closed = service.await.unwrap_or(Err(-7));
    if result? {
        send(2, closed.err().unwrap_or(0), &[])?;
    }
    Ok(())
}
