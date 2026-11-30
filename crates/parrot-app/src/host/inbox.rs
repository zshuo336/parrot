// SPDX-License-Identifier: AGPL-3.0-only
use super::GatewayRoutes;
use crate::{
    assemble::DeployError,
    durable::inbox::{InboxConfig, InboxHandler},
    hook_phase, ParrotAppHook,
};
use parrot::thread::{SupervisorStrategy, ThreadActorConfig, ThreadActorSystem, ThreadContext};
use parrot_api::{
    actor::{Actor, ActorState, EmptyConfig},
    errors::ActorError,
    types::{ActorResult, BoxedActorRef, BoxedFuture, BoxedMessage},
};
use parrot_remote::durable::{DurableReceiver, InboxHandle, TransactionalInbox};
use std::{
    collections::{hash_map::Entry, HashMap},
    sync::{Arc, Mutex, OnceLock},
};

type Slot = Arc<OnceLock<Arc<InboxHandle>>>;
#[derive(Default)]
pub(super) struct Routes(Mutex<HashMap<String, Slot>>);
impl Routes {
    pub(super) fn get(&self, path: &str) -> Option<Arc<dyn DurableReceiver>> {
        Some(self.0.lock().unwrap().get(path)?.get()?.clone())
    }
}

// Only the owner can remove its slot. A concurrent stop before publication
// removes this slot permanently, including when another owner reuses the path.
struct Route {
    routes: Arc<GatewayRoutes>,
    path: String,
}
impl Drop for Route {
    fn drop(&mut self) {
        self.routes.inboxes.0.lock().unwrap().remove(&self.path);
    }
}

pub(super) async fn spawn(
    engine: &Arc<ThreadActorSystem>,
    node: &str,
    routes: &Arc<GatewayRoutes>,
    path: &str,
    config: InboxConfig,
) -> Result<BoxedActorRef, DeployError> {
    if !parrot_config::actor_acl::canonical_actor_path(path) {
        return Err(DeployError::Config(
            "invalid transactional inbox path".into(),
        ));
    }
    let handler = InboxHandler::named(&config.handler).map_err(DeployError::Config)?;
    let slot = Slot::default();
    match routes.inboxes.0.lock().unwrap().entry(path.to_owned()) {
        Entry::Occupied(_) => {
            return Err(DeployError::Config(format!(
                "inbox path already owned: {path}"
            )))
        }
        Entry::Vacant(entry) => {
            entry.insert(slot.clone());
        }
    }
    let route = Route {
        routes: routes.clone(),
        path: path.to_owned(),
    };
    let inbox = handler
        .open(&config.directory, node, path)
        .await
        .map_err(|e| DeployError::Engine(e.to_string()))?;
    let handle = Arc::new(inbox.handle());
    if !config.retire_streams.is_empty() {
        handle
            .retire_streams(&config.retire_streams)
            .await
            .map_err(|e| DeployError::Engine(e.to_string()))?;
    }
    let actor = engine
        .spawn_at(
            InboxActor {
                route: Some(route),
                inbox,
            },
            path,
            None,
            ThreadActorConfig {
                supervisor_strategy: Some(SupervisorStrategy::Resume),
                ..Default::default()
            },
        )
        .await
        .map_err(|e| DeployError::Engine(e.to_string()))?;
    slot.get_or_init(|| handle);
    Ok(Box::new(actor))
}

struct InboxActor {
    route: Option<Route>,
    inbox: TransactionalInbox,
}
impl InboxActor {
    async fn close(&mut self) -> ActorResult<()> {
        self.route.take();
        self.inbox
            .close()
            .await
            .map_err(|e| ActorError::MessageHandlingError(e.to_string()))
    }
}
impl Actor for InboxActor {
    type Config = EmptyConfig;
    type Context = ThreadContext<Self>;

    fn receive_message<'a>(
        &'a mut self,
        msg: BoxedMessage,
        _: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            let hook = msg.downcast::<ParrotAppHook>().map_err(|_| {
                ActorError::MessageHandlingError("inbox requires transactional delivery".into())
            })?;
            match hook.0 {
                hook_phase::DRAIN => self.close().await?,
                hook_phase::START | hook_phase::STOP => {}
                _ => {
                    return Err(ActorError::MessageHandlingError(
                        "unknown inbox lifecycle phase".into(),
                    ))
                }
            }
            Ok(hook as BoxedMessage)
        })
    }
    fn before_stop<'a>(&'a mut self, _: &'a mut Self::Context) -> BoxedFuture<'a, ActorResult<()>> {
        Box::pin(self.close())
    }
    fn state(&self) -> ActorState {
        ActorState::Running
    }
}
