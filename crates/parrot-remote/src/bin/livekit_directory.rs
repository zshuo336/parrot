// SPDX-License-Identifier: AGPL-3.0-only
//! Loopback LiveKit bridge and room discovery client for a trusted local deployment.
use parrot_api::{
    receptionist::{ReceptionistEvent, ReceptionistGateway, ReceptionistKey, RegistrationScope},
    types::{BoxedActorRef, BoxedMessage},
};
use parrot_remote::{
    acl::AclRules,
    admin_v2::{v2_err, AdminArtifactRef, AdminInstancePolicy, ComponentDeploy},
    livekit::Track,
    LocalLookup, NodeAddr, RemoteActorRef, RemoteActorSystem, RemoteConfig, RemoteError,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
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

struct Deployments<'a> {
    publisher: &'a str,
    subscriber: &'a str,
    uri: &'a str,
    paths: HashSet<String>,
}

fn absent(error: &RemoteError) -> bool {
    matches!(
        error,
        RemoteError::AdminRejected {
            code: v2_err::COMPONENT_NOT_FOUND,
            ..
        }
    )
}

impl Deployments<'_> {
    async fn mount(
        &mut self,
        node: &Arc<RemoteActorSystem>,
        room: &str,
        sid: &str,
        path: &str,
    ) -> Result<()> {
        match node.component_status(RAY, path).await {
            Err(error) if absent(&error) => (),
            Err(error) => return Err(error.into()),
            Ok(_) => return Err("deployment path already in use".into()),
        }
        let config = json!({"room":room, "publisher":self.publisher, "subscriber":self.subscriber, "track_sid":sid});
        let component = ComponentDeploy {
            name: path
                .strip_prefix("/user/")
                .ok_or("invalid local path")?
                .into(),
            version: "1.0.0".into(),
            artifact: AdminArtifactRef::PyModule {
                module: "subscription".into(),
                uri: Some(self.uri.into()),
                runtime_env: None,
            },
            instances: AdminInstancePolicy::Singleton,
            config: Some(serde_json::to_vec(&config)?),
        };
        // The deployment can be committed even when its reply is lost.
        self.paths.insert(path.into());
        emit(json!({"reserved":path}))?;
        if node.deploy_component(RAY, component).await? != [path] {
            return Err("unexpected deployment paths".into());
        }
        Ok(())
    }

    async fn stop(&mut self, node: &Arc<RemoteActorSystem>, path: &str) -> Result<()> {
        if self.paths.contains(path) {
            match node.stop_component(RAY, path).await {
                Ok(()) => (),
                Err(error) if absent(&error) => (),
                Err(error) => return Err(error.into()),
            }
            self.paths.remove(path);
        }
        Ok(())
    }
}

async fn own(
    room: &str,
    port: u16,
    node: &Arc<RemoteActorSystem>,
    routes: &Routes,
    mut deployments: Option<Deployments<'_>>,
) -> Result<()> {
    node.connect(&NodeAddr::tcp(RAY, ([127, 0, 0, 1], port).into()))
        .await?;
    let mut leases: HashMap<String, Lease> = HashMap::new();
    let result = serve(room, node, routes, &mut leases, deployments.as_mut()).await;
    // EOF, malformed input and a broken reply pipe all retire the same owned state.
    routes.0.lock().unwrap().clear();
    for (_, lease) in leases {
        lease.scope.retire();
    }
    let mut errors = Vec::new();
    if let Some(mut owned) = deployments {
        for path in owned.paths.clone() {
            if let Err(error) = owned.stop(node, &path).await {
                errors.push(format!("{path}: {error}"));
            }
        }
    }
    if !errors.is_empty() {
        return Err(format!("controller: {result:?}; retirement: {}", errors.join(", ")).into());
    }
    result
}

async fn serve(
    room: &str,
    node: &Arc<RemoteActorSystem>,
    routes: &Routes,
    leases: &mut HashMap<String, Lease>,
    mut deployments: Option<&mut Deployments<'_>>,
) -> Result<()> {
    let registry = node.receptionist_gateway();
    let room_key = ReceptionistKey::new(Track::room_key(room))?;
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
                if let Some(owned) = deployments.as_deref_mut() {
                    owned.mount(node, room, &item.sid, &path).await?;
                }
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
            if let Some(owned) = deployments.as_deref_mut() {
                owned.stop(node, &path).await?;
            }
        }
        emit(json!({"path":path, "published":item.published}))?;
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
    let (mode, room, port, sid, deployments) = match args.as_slice() {
        [mode, room, port] if mode == "owner" || mode == "watch" => (mode, room, port, None, None),
        [mode, room, port, sid] if mode == "watch" => (mode, room, port, Some(sid), None),
        [mode, room, port, publisher, subscriber, uri] if mode == "manage" => (mode, room, port, None,
            Some(Deployments { publisher, subscriber, uri, paths: HashSet::new() })),
        _ => return Err("usage: owner ROOM PORT | watch ROOM PORT [SID] | manage ROOM PORT PUBLISHER SUBSCRIBER MODULE_URI".into()),
    };
    let reader = format!("livekit-reader-{}", uuid::Uuid::new_v4().simple());
    let id = match mode.as_str() {
        "owner" | "manage" => OWNER,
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
    let result = if mode != "watch" {
        own(room, port, &node, &routes, deployments).await
    } else {
        watch(room, sid, port, &node).await
    };
    node.shutdown().await?;
    result
}
