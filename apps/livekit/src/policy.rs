// SPDX-License-Identifier: AGPL-3.0-only
use parrot::actix::{ActixActor, ActixContext};
use parrot_api::{
    actor::{ActixEngineExt, Actor, ActorState, EmptyConfig},
    types::{ActorResult, BoxedActorRef, BoxedFuture, BoxedMessage},
};
use parrot_remote::{
    acl::{AclDecision, RouteAcl},
    livekit::Track,
    LocalLookup,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub source_realm: String,
    pub target_realm: String,
    pub acl: RouteAcl,
}

impl Binding {
    pub fn load(path: Option<&String>) -> super::Result<Self> {
        let binding: Self = match path {
            Some(path) => serde_json::from_reader(std::fs::File::open(path)?)?,
            None => Self {
                source_realm: "local".into(),
                target_realm: "local".into(),
                acl: RouteAcl::default(),
            },
        };
        RouteAcl::validate_principal(&binding.source_realm)?;
        RouteAcl::validate_principal(&binding.target_realm)?;
        binding.acl.validate()?;
        Ok(binding)
    }
}

#[derive(Default)]
pub struct Roster {
    pub viewer_sid: Option<String>,
    pub tracks: HashSet<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    viewer_sid: String,
    track_sid: String,
}

struct Decision(bool);

parrot_api::message::inventory::submit! {
    parrot_api::message::CodecRegistration {
        type_key: "bin:livekit/CheckSubscription",
        type_id: std::any::TypeId::of::<Request>(),
        encode: |msg| serde_json::to_vec(msg.downcast_ref::<Request>().ok_or("invalid policy query")?)
            .map_err(|e| e.to_string()),
        decode: |bytes| serde_json::from_slice::<Request>(bytes)
            .map(|query| Box::new(query) as BoxedMessage).map_err(|e| e.to_string()),
    }
}
parrot_api::message::inventory::submit! {
    parrot_api::message::CodecRegistration {
        type_key: "bin:livekit/SubscriptionDecision",
        type_id: std::any::TypeId::of::<Decision>(),
        encode: |msg| Ok(vec![u8::from(msg.downcast_ref::<Decision>().ok_or("invalid decision")?.0)]),
        decode: |bytes| match bytes {
            [value @ (0 | 1)] => Ok(Box::new(Decision(*value == 1)) as BoxedMessage),
            _ => Err("invalid subscription decision".into()),
        },
    }
}

pub struct Policy {
    pub room: String,
    pub binding: Arc<Binding>,
    pub roster: Roster,
}
impl ActixEngineExt for Policy {}
impl Actor for Policy {
    type Config = EmptyConfig;
    type Context = ActixContext<ActixActor<Self>>;
    fn state(&self) -> ActorState {
        ActorState::Running
    }
    fn use_async_handler(&self) -> bool {
        true
    }
    fn receive_message<'a>(
        &'a mut self,
        msg: BoxedMessage,
        _: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            let msg = match msg.downcast::<Roster>() {
                Ok(roster) => {
                    self.roster = *roster;
                    return Ok(Box::new(()) as BoxedMessage);
                }
                Err(msg) => msg,
            };
            let request = msg
                .downcast::<Request>()
                .map_err(|_| super::invalid("expected policy query"))?;
            let target = format!(
                "parrot://{}/{}",
                self.binding.target_realm,
                Track::receptionist_key(&self.room, &request.track_sid)
            );
            let allow = self.roster.viewer_sid.as_deref() == Some(request.viewer_sid.as_str())
                && self.roster.tracks.contains(&request.track_sid)
                && self
                    .binding
                    .acl
                    .check_route(&self.binding.source_realm, &target)
                    == AclDecision::Allow;
            Ok(Box::new(Decision(allow)) as BoxedMessage)
        })
    }
}

#[derive(Default)]
pub struct Directory(pub Mutex<Option<(String, BoxedActorRef)>>);

#[async_trait::async_trait]
impl LocalLookup for Directory {
    async fn lookup(&self, path: &str) -> Option<BoxedActorRef> {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(p, _)| p == path)
            .map(|(_, actor)| actor.clone_boxed())
    }
}
