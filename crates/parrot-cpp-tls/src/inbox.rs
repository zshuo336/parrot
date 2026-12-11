// SPDX-License-Identifier: AGPL-3.0-only
//! An authenticated durable actor whose state transition is supplied by C/C++.
use crate::durable_ffi::{credentials, path, runtime, status, text, CLOSED, INVALID, RUNTIME};
use parrot_api::address::ActorRef;
use parrot_config::actor_acl::ActorAcl;
use parrot_remote::{
    bytes::Bytes,
    durable::{
        DurableEnvelope, DurableReceiver, InboxError, InboxHandle, InboxLimits, TransactionalInbox,
    },
    LocalLookup, RemoteActorSystem, RemoteConfig,
};
use std::{
    collections::BTreeSet,
    ffi::{c_char, c_void},
    sync::Arc,
};
use tokio::runtime::Runtime;

#[repr(C)]
pub struct ByteView {
    data: *const u8,
    len: usize,
}
impl From<&[u8]> for ByteView {
    fn from(bytes: &[u8]) -> Self {
        Self {
            data: bytes.as_ptr(),
            len: bytes.len(),
        }
    }
}
impl ByteView {
    unsafe fn copy(&self, limit: usize) -> Result<Bytes, i32> {
        if self.len > limit {
            return Err(-4);
        }
        if self.len == 0 {
            return Ok(Bytes::new());
        }
        if self.data.is_null() {
            return Err(INVALID);
        }
        Ok(Bytes::copy_from_slice(std::slice::from_raw_parts(
            self.data, self.len,
        )))
    }
}

#[repr(C)]
pub struct Message {
    source: ByteView,
    session: ByteView,
    type_key: ByteView,
    payload: ByteView,
    sequence: u64,
}
pub struct Update {
    next: Result<Option<Bytes>, i32>,
    limit: usize,
    context: Option<parrot_api::trace::TraceContext>,
}
type Transition = unsafe extern "C" fn(ByteView, *const Message, *mut Update, *mut c_void) -> i32;
struct Handler {
    transition: Transition,
    user: *mut c_void,
    limit: usize,
}
// C grants exclusive callback use to one inbox worker and keeps user live until close.
unsafe impl Send for Handler {}
impl Handler {
    fn apply(&self, state: &[u8], envelope: &DurableEnvelope) -> Result<Bytes, String> {
        let message = Message {
            source: envelope.source.as_bytes().into(),
            session: envelope.session.as_bytes().into(),
            type_key: envelope.type_key.as_bytes().into(),
            payload: envelope.payload.as_ref().into(),
            sequence: envelope.sequence,
        };
        let mut update = Update {
            next: Ok(None),
            limit: self.limit,
            context: parrot_api::trace::TraceContext::current(),
        };
        let rc = unsafe { (self.transition)(state.into(), &message, &mut update, self.user) };
        if rc != 0 {
            return Err(format!("C inbox transition failed ({rc})"));
        }
        update
            .next
            .map_err(|code| format!("C inbox set_state failed ({code})"))?
            .ok_or_else(|| "C inbox transition omitted state".into())
    }
}
/// # Safety
/// update is borrowed from the active transition; out points to 32 writable bytes.
#[no_mangle]
pub unsafe extern "C" fn pl_inbox_transition_trace_v1(
    update: *const Update,
    out: *mut [u8; 32],
) -> i32 {
    status(|| {
        let update = update.as_ref().ok_or(INVALID)?;
        let out = out.as_mut().ok_or(INVALID)?;
        *out = [0; 32];
        if let Some(context) = &update.context {
            out[..16].copy_from_slice(&context.trace_id());
            out[16..24].copy_from_slice(&context.span_id());
            out[24..].copy_from_slice(&context.parent_span_id().ok_or(RUNTIME)?);
        }
        Ok(())
    })
}
/// # Safety
/// update belongs to this active callback. next points to len live bytes.
#[no_mangle]
pub unsafe extern "C" fn pl_inbox_set_state(update: *mut Update, next: ByteView) -> i32 {
    status(|| {
        let update = update.as_mut().ok_or(INVALID)?;
        match &update.next {
            Err(_) => return Err(INVALID),
            Ok(Some(_)) => {
                update.next = Err(INVALID);
                return Err(INVALID);
            }
            Ok(None) => {}
        }
        // Keep the transition rejected if copying unwinds through the ABI guard.
        update.next = Err(RUNTIME);
        update.next = next.copy(update.limit).map(Some);
        update.next.as_ref().map(|_| ()).map_err(|&code| code)
    })
}

struct Endpoint {
    path: String,
    inbox: Arc<InboxHandle>,
}
#[async_trait::async_trait]
impl LocalLookup for Endpoint {
    async fn lookup(&self, _: &str) -> Option<Box<dyn ActorRef>> {
        None
    }
    fn durable_receiver(&self, path: &str) -> Option<Arc<dyn DurableReceiver>> {
        (path == self.path).then(|| self.inbox.clone() as Arc<dyn DurableReceiver>)
    }
}
pub struct Receiver {
    inbox: TransactionalInbox,
    system: Arc<RemoteActorSystem>,
    runtime: Runtime,
}
fn code(e: InboxError) -> i32 {
    match e {
        InboxError::Invalid(_) | InboxError::Gap { .. } => INVALID,
        InboxError::Closed => CLOSED,
        InboxError::Capacity => -4,
        InboxError::Business(_) => -5,
        InboxError::Storage(_) => -6,
        InboxError::Panicked => RUNTIME,
    }
}

/// # Safety
/// All strings, the grant array and initial bytes must be valid during open.
/// The callback and its user data remain live until close returns.
#[no_mangle]
pub unsafe extern "C" fn pl_inbox_open(
    directory: *const c_char,
    node: *const c_char,
    bind: *const c_char,
    actor_path: *const c_char,
    tls_dir: *const c_char,
    grants: *const *const c_char,
    grant_count: usize,
    initial: ByteView,
    max_state_bytes: usize,
    transition: Option<Transition>,
    user: *mut c_void,
    out: *mut *mut Receiver,
    port: *mut u16,
) -> i32 {
    status(|| {
        let out = out.as_mut().ok_or(INVALID)?;
        *out = std::ptr::null_mut();
        let port = port.as_mut().ok_or(INVALID)?;
        *port = 0;
        if grants.is_null()
            || !(1..=4096).contains(&grant_count)
            || !(1..=InboxLimits::default().max_state_bytes).contains(&max_state_bytes)
        {
            return Err(INVALID);
        }
        let mut allowed = BTreeSet::new();
        for &ptr in std::slice::from_raw_parts(grants, grant_count) {
            allowed.insert(text(ptr)?.to_owned());
        }
        let node = text(node)?;
        let path_name = text(actor_path)?;
        let directory = path(directory)?;
        let acl = ActorAcl([(path_name.to_owned(), allowed)].into());
        acl.validate().map_err(|_| INVALID)?;
        let mut cfg = RemoteConfig::tcp(node, Some(text(bind)?.parse().map_err(|_| INVALID)?))
            .with_mtls(credentials(tls_dir)?, []);
        cfg.actor_acl = Some(acl);
        let initial = initial.copy(max_state_bytes)?;
        let handler = Handler {
            transition: transition.ok_or(INVALID)?,
            user,
            limit: max_state_bytes,
        };
        let runtime = runtime()?;
        let (inbox, system, bound) = runtime.block_on(async {
            let inbox = TransactionalInbox::open(
                directory,
                node,
                path_name,
                initial,
                InboxLimits {
                    max_state_bytes,
                    ..Default::default()
                },
                move |state, message| handler.apply(state, message),
            )
            .await
            .map_err(code)?;
            let system = RemoteActorSystem::new(
                cfg,
                Arc::new(Endpoint {
                    path: path_name.to_owned(),
                    inbox: Arc::new(inbox.handle()),
                }),
            )
            .map_err(|_| INVALID)?;
            system.start().await.map_err(|_| RUNTIME)?;
            let bound = system.local_addr().ok_or(RUNTIME)?.port();
            Ok::<_, i32>((inbox, system, bound))
        })?;
        *out = Box::into_raw(Box::new(Receiver {
            inbox,
            system,
            runtime,
        }));
        *port = bound;
        Ok(())
    })
}

/// # Safety
/// Caller provides valid separate output slots and capacity writable buffer bytes.
#[no_mangle]
pub unsafe extern "C" fn pl_inbox_snapshot(
    receiver: *const Receiver,
    buffer: *mut u8,
    capacity: usize,
    size: *mut usize,
    revision: *mut u64,
) -> i32 {
    status(|| {
        let receiver = receiver.as_ref().ok_or(INVALID)?;
        if size.is_null() || revision.is_null() || (capacity != 0 && buffer.is_null()) {
            return Err(INVALID);
        }
        let view = receiver.inbox.handle().snapshot();
        if let Some(error) = view.terminal_error {
            return Err(code(error));
        }
        *size = view.state.len();
        *revision = view.revision;
        if capacity < view.state.len() {
            return Err(-4);
        }
        if !view.state.is_empty() {
            std::ptr::copy_nonoverlapping(view.state.as_ptr(), buffer, view.state.len());
        }
        Ok(())
    })
}
/// # Safety
/// Consume once, outside callbacks, after all external users return.
#[no_mangle]
pub unsafe extern "C" fn pl_inbox_close(receiver: *mut Receiver) -> i32 {
    status(|| {
        if receiver.is_null() {
            return Err(INVALID);
        }
        let mut receiver = Box::from_raw(receiver);
        let shutdown = receiver.runtime.block_on(receiver.system.shutdown());
        let closed = receiver.runtime.block_on(receiver.inbox.close());
        closed.map_err(code)?;
        shutdown.map_err(|_| RUNTIME)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_can_return_a_copy_of_each_borrowed_view() {
        unsafe extern "C" fn select(
            state: ByteView,
            message: *const Message,
            update: *mut Update,
            _: *mut c_void,
        ) -> i32 {
            let message = &*message;
            let view = match message.sequence {
                1 => &state,
                2 => &message.source,
                3 => &message.session,
                4 => &message.type_key,
                5 => &message.payload,
                _ => {
                    return pl_inbox_set_state(
                        update,
                        ByteView {
                            data: std::ptr::null(),
                            len: 0,
                        },
                    )
                }
            };
            pl_inbox_set_state(
                update,
                ByteView {
                    data: view.data,
                    len: view.len,
                },
            )
        }
        let handler = Handler {
            transition: select,
            user: std::ptr::null_mut(),
            limit: 32,
        };
        let copies = {
            let state = vec![0, 255, 1];
            let mut message = DurableEnvelope {
                source: "source.test".into(),
                session: "session".into(),
                receiver: "receiver.test".into(),
                path: "/counter".into(),
                sequence: 1,
                type_key: "counter:add".into(),
                payload: Bytes::from(vec![255, 0, 2]),
            };
            (1..=6)
                .map(|sequence| {
                    message.sequence = sequence;
                    handler.apply(&state, &message).unwrap()
                })
                .collect::<Vec<_>>()
        };
        let expected: [&[u8]; 6] = [
            &[0, 255, 1],
            b"source.test",
            b"session",
            b"counter:add",
            &[255, 0, 2],
            &[],
        ];
        for (copy, expected) in copies.iter().zip(expected) {
            assert_eq!(copy.as_ref(), expected);
        }
    }
}
