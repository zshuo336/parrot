// SPDX-License-Identifier: AGPL-3.0-only
//! Blocking C ABI for the authenticated, transactional outbox.
use parrot_api::address::ActorRef;
use parrot_remote::{
    durable::{DurableOutbox, OutboxConfig, OutboxError},
    tls::TlsConfig,
    LocalLookup, NodeAddr, RemoteActorSystem, RemoteConfig,
};
use std::{
    ffi::{c_char, CStr, OsStr},
    os::unix::ffi::OsStrExt,
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::runtime::Runtime;

const INVALID: i32 = -1;
const CLOSED: i32 = -2;
const TIMEOUT: i32 = -3;
const RUNTIME: i32 = -7;

pub struct Sender {
    outbox: DurableOutbox,
    system: Arc<RemoteActorSystem>,
    runtime: Runtime,
}

struct NoActors;
#[async_trait::async_trait]
impl LocalLookup for NoActors {
    async fn lookup(&self, _: &str) -> Option<Box<dyn ActorRef>> {
        None
    }
}

fn status(f: impl FnOnce() -> Result<(), i32>) -> i32 {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => 0,
        Ok(Err(rc)) => rc,
        Err(_) => RUNTIME,
    }
}

fn code(error: OutboxError) -> i32 {
    match error {
        OutboxError::Invalid(_) => INVALID,
        OutboxError::Closed => CLOSED,
        OutboxError::Capacity => -4,
        OutboxError::Rejected(_) => -5,
        OutboxError::Storage(_) => -6,
        OutboxError::Worker(_) => RUNTIME,
    }
}

// All string pointers are borrowed from the C caller for this call only.
unsafe fn cstr<'a>(value: *const c_char) -> Result<&'a CStr, i32> {
    if value.is_null() {
        Err(INVALID)
    } else {
        Ok(CStr::from_ptr(value))
    }
}
unsafe fn text<'a>(value: *const c_char) -> Result<&'a str, i32> {
    cstr(value)?.to_str().map_err(|_| INVALID)
}
unsafe fn path<'a>(value: *const c_char) -> Result<&'a Path, i32> {
    let bytes = cstr(value)?.to_bytes();
    if bytes.is_empty() {
        return Err(INVALID);
    }
    Ok(Path::new(OsStr::from_bytes(bytes)))
}

/// # Safety
/// Inputs must be terminated strings. The caller owns the returned handle.
#[no_mangle]
pub unsafe extern "C" fn pl_outbox_open(
    directory: *const c_char,
    source: *const c_char,
    peer: *const c_char,
    actor_path: *const c_char,
    session: *const c_char,
    tls_dir: *const c_char,
    out: *mut *mut Sender,
) -> i32 {
    status(|| {
        let out = out.as_mut().ok_or(INVALID)?;
        *out = std::ptr::null_mut();
        let directory = path(directory)?;
        let credentials = path(tls_dir)?;
        let peer: NodeAddr = text(peer)?.parse().map_err(|_| INVALID)?;
        if peer.scheme != "tcp" || !peer.identity_is_explicit {
            return Err(INVALID);
        }
        let tls = TlsConfig::from_file_paths(
            &credentials.join("cert.pem"),
            &credentials.join("key.pem"),
            &credentials.join("ca.pem"),
        )
        .map_err(|_| INVALID)?;
        let config = RemoteConfig::tcp(text(source)?, None).with_mtls(tls, []);
        let actor_path = text(actor_path)?;
        let session = text(session)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|_| RUNTIME)?;
        let (system, outbox) = runtime.block_on(async {
            let system = RemoteActorSystem::new(config, Arc::new(NoActors)).map_err(|_| INVALID)?;
            system.start().await.map_err(|_| RUNTIME)?;
            let config = OutboxConfig {
                transactional: true,
                idempotent_submissions: true,
                ..Default::default()
            };
            match DurableOutbox::open(directory, &system, peer, actor_path, session, config).await {
                Ok(outbox) => Ok((system, outbox)),
                Err(error) => {
                    let _ = system.shutdown().await;
                    Err(code(error))
                }
            }
        })?;
        *out = Box::into_raw(Box::new(Sender {
            outbox,
            system,
            runtime,
        }));
        Ok(())
    })
}

/// # Safety
/// Handle, strings and output slot must be live. A nonempty payload points to len bytes.
#[no_mangle]
pub unsafe extern "C" fn pl_outbox_submit(
    sender: *const Sender,
    id: *const c_char,
    key: *const c_char,
    bytes: *const u8,
    len: usize,
    sequence: *mut u64,
) -> i32 {
    status(|| {
        let sequence = sequence.as_mut().ok_or(INVALID)?;
        *sequence = 0;
        let sender = sender.as_ref().ok_or(INVALID)?;
        let id = text(id)?;
        let key = text(key)?;
        if len > parrot_remote::frame::MAX_FRAME_LEN as usize || (len > 0 && bytes.is_null()) {
            return Err(INVALID);
        }
        let payload = if len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(bytes, len)
        };
        *sequence = sender
            .runtime
            .block_on(sender.outbox.handle().enqueue_idempotent(id, key, payload))
            .map_err(code)?;
        Ok(())
    })
}

/// # Safety
/// Handle must stay live until this call returns.
#[no_mangle]
pub unsafe extern "C" fn pl_outbox_wait(
    sender: *const Sender,
    sequence: u64,
    timeout_ms: u32,
) -> i32 {
    status(|| {
        let sender = sender.as_ref().ok_or(INVALID)?;
        if timeout_ms == 0 {
            return Err(INVALID);
        }
        sender.runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_millis(timeout_ms.into()),
                sender.outbox.handle().wait_acked(sequence),
            )
            .await
            .map_err(|_| TIMEOUT)?
            .map_err(code)
        })
    })
}

/// # Safety
/// Handle and two distinct output slots must stay live for this call.
#[no_mangle]
pub unsafe extern "C" fn pl_outbox_status(
    sender: *const Sender,
    accepted: *mut u64,
    acked: *mut u64,
) -> i32 {
    status(|| {
        let sender = sender.as_ref().ok_or(INVALID)?;
        if accepted.is_null() || acked.is_null() || accepted == acked {
            return Err(INVALID);
        }
        let status = sender.outbox.handle().status();
        *accepted = status.last_enqueued;
        *acked = status.last_acked;
        Ok(())
    })
}

/// # Safety
/// Consume a live handle exactly once, with no concurrent users.
#[no_mangle]
pub unsafe extern "C" fn pl_outbox_close(sender: *mut Sender) -> i32 {
    status(|| {
        if sender.is_null() {
            return Err(INVALID);
        }
        let mut sender = Box::from_raw(sender);
        let closed = sender.runtime.block_on(sender.outbox.close());
        let shutdown = sender.runtime.block_on(sender.system.shutdown());
        closed.map_err(code)?;
        shutdown.map_err(|_| RUNTIME)
    })
}
