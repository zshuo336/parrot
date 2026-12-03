// SPDX-License-Identifier: AGPL-3.0-only
use super::{
    Actor, ActorResult, BoxedFuture, BoxedMessage, Duration, EmptyConfig, LiteEcho,
    RemoteActorSystem, ThreadContext,
};
use parrot_api::errors::ActorError;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

pub(super) struct Forwarder {
    server: Weak<RemoteActorSystem>,
    effects: PathBuf,
}
impl Forwarder {
    pub(super) fn new(server: &Arc<RemoteActorSystem>, effects: &Path) -> Self {
        Self {
            server: Arc::downgrade(server),
            effects: effects.to_owned(),
        }
    }
}

impl Actor for Forwarder {
    type Config = EmptyConfig;
    type Context = ThreadContext<Self>;

    fn receive_message<'a>(
        &'a mut self,
        message: BoxedMessage,
        _: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            let input = message.downcast_ref::<LiteEcho>().unwrap();
            let server = self.server.upgrade().unwrap();
            let target = server
                .remote_ref("parrot://reader.test/user/worker")
                .unwrap();
            target
                .deliver_with_ack(Box::new(input.clone()), Duration::from_secs(5))
                .await?;
            // A successful inner receipt must already have made the Node handler's write visible.
            let effect = std::fs::read(self.effects.join("typescript")).unwrap_or_default();
            if effect.last() != input.0.last() {
                return Err(ActorError::MessageHandlingError(
                    "early TypeScript receipt".into(),
                ));
            }
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.effects.join("rust"))
                .unwrap()
                .write_all(&input.0)
                .unwrap();
            Ok(Box::new(()) as BoxedMessage)
        })
    }
    fn state(&self) -> parrot_api::actor::ActorState {
        parrot_api::actor::ActorState::Running
    }
}
