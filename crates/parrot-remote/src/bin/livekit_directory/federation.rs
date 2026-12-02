// SPDX-License-Identifier: AGPL-3.0-only
//! Certificate-gated entry to the managed tracks of one room and subscriber.
use super::*;
use parrot_api::{
    address::ActorRef,
    errors::ActorError,
    types::{ActorResult, BoxedFuture},
};
use parrot_remote::security::RemoteSecurity;
use std::time::Duration;

const SERVICE: &str = "/user/livekit-subscription";

#[derive(serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Subscription {
    track_sid: String,
    subscribed: bool,
}

parrot_api::message::inventory::submit! {
    parrot_api::message::CodecRegistration {
        type_key: "bin:livekit/RoomSubscription",
        type_id: std::any::TypeId::of::<Subscription>(),
        encode: |msg| serde_json::to_vec(msg.downcast_ref::<Subscription>().ok_or("invalid subscription")?)
            .map_err(|e| e.to_string()),
        decode: |bytes| {
            let req: Subscription = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
            if req.track_sid.is_empty() || req.track_sid.len() > 256 { return Err("invalid track SID".into()); }
            Ok(Box::new(req) as BoxedMessage)
        },
    }
}

#[derive(Clone, Debug)]
struct Subscriptions {
    routes: Arc<Routes>,
}

#[async_trait::async_trait]
impl LocalLookup for Subscriptions {
    async fn lookup(&self, path: &str) -> Option<BoxedActorRef> {
        (path == SERVICE).then(|| self.clone_boxed())
    }
}

impl ActorRef for Subscriptions {
    fn send<'a>(&'a self, msg: BoxedMessage) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        self.send_with_timeout(msg, None)
    }
    fn send_with_timeout<'a>(
        &'a self,
        msg: BoxedMessage,
        timeout: Option<Duration>,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            let req = msg.downcast::<Subscription>().map_err(|_| {
                ActorError::MessageHandlingError("expected room subscription".into())
            })?;
            let target = {
                let routes = self.routes.0.lock().unwrap();
                let mut matches = routes.values().filter(|(sid, _)| sid == &req.track_sid);
                let target = matches.next().map(|(_, target)| target.clone());
                if matches.next().is_some() {
                    return Err(ActorError::InternalError("ambiguous track SID".into()));
                }
                target
            };
            match target {
                Some(target) => {
                    target
                        .send_with_timeout(Box::new(SetSubscribed(req.subscribed)), timeout)
                        .await
                }
                None => {
                    Ok(Box::new(SubscriptionResult("track-unavailable".into())) as BoxedMessage)
                }
            }
        })
    }
    fn deliver<'a>(&'a self, _: BoxedMessage) -> BoxedFuture<'a, ActorResult<()>> {
        Box::pin(async {
            Err(ActorError::MessageHandlingError(
                "subscription requires ASK".into(),
            ))
        })
    }
    fn stop<'a>(&'a self) -> BoxedFuture<'a, ActorResult<()>> {
        Box::pin(async {
            Err(ActorError::MessageHandlingError(
                "room owns subscription service".into(),
            ))
        })
    }
    fn path(&self) -> String {
        SERVICE.into()
    }
    fn is_alive<'a>(&'a self) -> BoxedFuture<'a, bool> {
        Box::pin(async { true })
    }
    fn clone_boxed(&self) -> BoxedActorRef {
        Box::new(self.clone())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

async fn config(file: &str) -> Result<RemoteConfig> {
    let resolved = parrot_config::ParrotConfig::default()
        .load_file(file)?
        .build()?;
    let config = RemoteConfig::from_resolved_async(&resolved, Duration::from_secs(5)).await?;
    if !matches!(config.security, RemoteSecurity::MutualTls { .. }) || config.scheme != "tcp" {
        return Err("LiveKit federation requires mTLS over TCP".into());
    }
    Ok(config)
}

fn require_grants(config: &RemoteConfig) -> Result<()> {
    if !config
        .actor_acl
        .as_ref()
        .and_then(|acl| acl.0.get(SERVICE))
        .is_some_and(|nodes| !nodes.is_empty())
    {
        return Err("configure remote.security.actor_acl for /user/livekit-subscription".into());
    }
    Ok(())
}

pub(super) async fn listen(file: &str, routes: Arc<Routes>) -> Result<Arc<RemoteActorSystem>> {
    let config = config(file).await?;
    require_grants(&config)?;
    let node = RemoteActorSystem::new(config, Arc::new(Subscriptions { routes }))?;
    node.start().await?;
    Ok(node)
}

struct Next(Option<String>);
#[async_trait::async_trait]
impl LocalLookup for Next {
    async fn lookup(&self, _: &str) -> Option<BoxedActorRef> {
        None
    }
    fn forwarding_target(&self, path: &str) -> Option<String> {
        self.0.as_ref().filter(|_| path == SERVICE).cloned()
    }
}

pub(super) async fn command(args: &[String]) -> Result<()> {
    let usage =
        "usage: relay CONFIG NEXT_NODE ADDR | subscribe CONFIG NEXT_NODE ADDR TRACK_SID true|false";
    let (file, next, addr, request) = match args {
        [mode, file, next, addr] if mode == "relay" => (file, next, addr, None),
        [mode, file, next, addr, sid, flag] if mode == "subscribe" => (
            file,
            next,
            addr,
            Some(Subscription {
                track_sid: sid.clone(),
                subscribed: flag.parse()?,
            }),
        ),
        _ => return Err(usage.into()),
    };
    let config = config(file).await?;
    if request.is_none() {
        require_grants(&config)?;
    }
    let address = NodeAddr::tcp(next, addr.parse()?);
    let target = format!("parrot://{next}{SERVICE}");
    let lookup = Next(request.is_none().then(|| target.clone()));
    let node = RemoteActorSystem::new(config, Arc::new(lookup))?;
    node.start().await?;
    let result: Result<()> = async {
        node.connect(&address).await?;
        if let Some(request) = request {
            let result = node.remote_ref(&target)?
                .send_with_timeout(Box::new(request), Some(Duration::from_secs(15)))
                .await?;
            let receipt = result.downcast_ref::<SubscriptionResult>().ok_or("invalid subscription receipt")?;
            emit(json!({"subscription":receipt.0}))?;
        } else {
            emit(json!({"port":node.local_addr().ok_or("missing relay listener")?.port(), "next":next}))?;
            #[cfg(unix)]
            {
                let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
                tokio::select! { _ = term.recv() => (), signal = tokio::signal::ctrl_c() => signal? }
            }
            #[cfg(not(unix))]
            tokio::signal::ctrl_c().await?;
            emit(json!({"next":next, "relayed_asks": parrot_remote::RelayMetrics::relayed_ask()}))?;
        }
        Ok(())
    }.await;
    node.shutdown().await?;
    result
}
