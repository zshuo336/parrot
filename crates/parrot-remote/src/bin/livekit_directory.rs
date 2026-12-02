// SPDX-License-Identifier: AGPL-3.0-only
//! Loopback LiveKit bridge and room discovery client for a trusted local deployment.
use parrot_api::{
    receptionist::{ReceptionistEvent, ReceptionistGateway, ReceptionistKey, RegistrationScope},
    types::{BoxedActorRef, BoxedMessage},
};
use parrot_remote::{
    acl::AclRules, livekit::Track, LocalLookup, NodeAddr, RemoteActorRef, RemoteActorSystem,
    RemoteConfig,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::HashMap,
    error::Error,
    io::{self, BufRead, Write},
    sync::{Arc, Mutex},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const OWNER: &str = "livekit-owner";
const RAY: &str = "ray-gw-1";

struct SetSubscribed(bool);
struct SubscriptionResult(String);

parrot_api::message::inventory::submit! {
    parrot_api::message::CodecRegistration {
        type_key: "bin:livekit/SetSubscribed",
        type_id: std::any::TypeId::of::<SetSubscribed>(),
        encode: |msg| Ok(vec![u8::from(msg.downcast_ref::<SetSubscribed>().ok_or("subscription type")?.0)]),
        decode: |bytes| match bytes {
            [value @ (0 | 1)] => Ok(Box::new(SetSubscribed(*value == 1)) as BoxedMessage),
            _ => Err("expected one subscription flag".into()),
        },
    }
}
parrot_api::message::inventory::submit! {
    parrot_api::message::CodecRegistration {
        type_key: "bin:livekit/SubscriptionResult",
        type_id: std::any::TypeId::of::<SubscriptionResult>(),
        encode: |msg| Ok(msg.downcast_ref::<SubscriptionResult>().ok_or("receipt type")?.0.as_bytes().to_vec()),
        decode: |bytes| match bytes {
            b"accepted" | b"denied" | b"track-unavailable" =>
                Ok(Box::new(SubscriptionResult(String::from_utf8(bytes.to_vec()).unwrap())) as BoxedMessage),
            _ => Err("unexpected subscription result".into()),
        },
    }
}

#[derive(Default)]
struct Routes(Mutex<HashMap<String, RemoteActorRef>>);

#[async_trait::async_trait]
impl LocalLookup for Routes {
    async fn lookup(&self, path: &str) -> Option<BoxedActorRef> {
        self.0
            .lock()
            .unwrap()
            .get(path)
            .cloned()
            .map(|r| Box::new(r) as BoxedActorRef)
    }
}

fn emit(value: serde_json::Value) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{value}")?;
    out.flush()?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Publication {
    sid: String,
    path: String,
    published: bool,
}

struct Lease {
    sid: String,
    scope: Arc<RegistrationScope>,
}

async fn own(room: &str, port: u16, node: &Arc<RemoteActorSystem>, routes: &Routes) -> Result<()> {
    node.connect(&NodeAddr::tcp(RAY, ([127, 0, 0, 1], port).into()))
        .await?;
    let registry = node.receptionist_gateway();
    let room_key = ReceptionistKey::new(Track::room_key(room))?;
    let mut leases: HashMap<String, Lease> = HashMap::new();
    emit(json!({"port": node.local_addr().ok_or("missing listener")?.port()}))?;
    // The trusted controller owns stdin. Runtime workers continue processing network traffic.
    let mut input = io::stdin().lock();
    let mut line = String::new();
    loop {
        line.clear();
        use io::Read;
        if input.by_ref().take(2049).read_line(&mut line)? == 0 {
            break;
        }
        if line.len() > 2048 {
            return Err("oversized publication command".into());
        }
        let item: Publication = serde_json::from_str(&line)?;
        if item.sid.is_empty()
            || item.sid.len() > 256
            || !item
                .path
                .strip_prefix("/user/lk-")
                .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err("invalid publication identity or deployment path".into());
        }
        let path = item.path;
        if let Some(lease) = leases.get(&path) {
            if lease.sid != item.sid {
                return Err("deployment path already bound".into());
            }
        }
        if item.published {
            if !leases.contains_key(&path) {
                let target = node.remote_ref(&format!("parrot://{RAY}{path}"))?;
                let scope = Arc::new(RegistrationScope::default());
                routes.0.lock().unwrap().insert(path.clone(), target);
                // Both publications belong to the same physical deployment.
                let exact = ReceptionistKey::new(Track::receptionist_key(room, &item.sid))?;
                for key in [exact, room_key.clone()] {
                    if let Err(error) = registry
                        .register_scoped(key, path.clone(), scope.clone())
                        .await
                    {
                        routes.0.lock().unwrap().remove(&path);
                        scope.retire();
                        return Err(error.into());
                    }
                }
                leases.insert(
                    path.clone(),
                    Lease {
                        sid: item.sid,
                        scope,
                    },
                );
            }
        } else if let Some(lease) = leases.remove(&path) {
            routes.0.lock().unwrap().remove(&path);
            lease.scope.retire();
            lease.scope.join().await?;
        }
        emit(json!({"path":path, "published":item.published}))?;
    }
    routes.0.lock().unwrap().clear();
    for (_, lease) in leases {
        lease.scope.retire();
    }
    Ok(())
}

async fn watch(
    room: &str,
    sid: Option<&String>,
    port: u16,
    node: &Arc<RemoteActorSystem>,
) -> Result<()> {
    let key = ReceptionistKey::new(match sid {
        Some(sid) => Track::receptionist_key(room, sid),
        None => Track::room_key(room),
    })?;
    let mut events = node.receptionist_gateway().subscribe(key).await?;
    node.connect(&NodeAddr::tcp(OWNER, ([127, 0, 0, 1], port).into()))
        .await?;
    emit(json!({"watching":room}))?;
    while let Some(event) = events.recv().await {
        let (published, path) = match event {
            ReceptionistEvent::Registered { remote_path, .. } => (true, remote_path),
            ReceptionistEvent::Unregistered { remote_path, .. } => (false, remote_path),
        };
        emit(json!({"published":published,"path":path}))?;
    }
    Err("discovery stream closed; reconnect for a fresh snapshot".into())
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let (mode, room, port, sid) = match args.as_slice() {
        [mode, room, port] => (mode, room, port, None),
        [mode, room, port, sid] if mode == "watch" => (mode, room, port, Some(sid)),
        _ => return Err("usage: livekit-directory owner|watch ROOM PEER_PORT [WATCH_SID]".into()),
    };
    let reader = format!("livekit-reader-{}", uuid::Uuid::new_v4().simple());
    let id = match mode.as_str() {
        "owner" => OWNER,
        "watch" => &reader,
        _ => return Err("expected owner or watch".into()),
    };
    let port = port.parse()?;
    let mut acl = AclRules::default();
    for role in [id, OWNER] {
        acl.roles.insert(role.into(), vec![Track::room_key(room)]);
    }
    let config = RemoteConfig::tcp(id, Some(([127, 0, 0, 1], 0).into()))
        .with_insecure_development()
        .with_receptionist_acl(acl);
    let routes = Arc::new(Routes::default());
    let node = RemoteActorSystem::new(config, routes.clone())?;
    node.start().await?;
    let result = if mode == "owner" {
        own(room, port, &node, &routes).await
    } else {
        watch(room, sid, port, &node).await
    };
    node.shutdown().await?;
    result
}
