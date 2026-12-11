// SPDX-License-Identifier: AGPL-3.0-only
//! Loopback LiveKit bridge and room discovery client for a trusted local deployment.
#[path = "livekit_directory/federation.rs"]
mod federation;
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

#[derive(Default, Debug)]
struct Routes(Mutex<HashMap<String, (String, RemoteActorRef)>>);

#[async_trait::async_trait]
impl LocalLookup for Routes {
    async fn lookup(&self, path: &str) -> Option<BoxedActorRef> {
        self.0
            .lock()
            .unwrap()
            .get(path)
            .map(|(_, r)| Box::new(r.clone()) as BoxedActorRef)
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
    policy: Option<PolicyEndpoint>,
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct PolicyEndpoint {
    port: u16,
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum DirectoryAction {
    Refresh,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Request {
    Action(DirectoryAction),
    Publication(Publication),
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
    port: u16,
    federation_port: Option<u16>,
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

fn retryable(error: &(dyn Error + 'static)) -> bool {
    match error.downcast_ref::<RemoteError>() {
        Some(RemoteError::AdminRejected { code, .. }) => {
            *code == parrot_remote::ErrCode::Overloaded as u16
        }
        Some(
            RemoteError::Transport(_)
            | RemoteError::UnknownNode(_)
            | RemoteError::OutboundFull
            | RemoteError::CallbacksFull(_),
        ) => true,
        _ => false,
    }
}

async fn ray_connected(node: &RemoteActorSystem) -> bool {
    node.links_snapshot()
        .await
        .into_iter()
        .any(|(id, sender, _)| id == RAY && !sender.is_closed())
}

async fn withdraw(path: &str, routes: &Routes, leases: &mut HashMap<String, Lease>) -> Result<()> {
    if let Some(lease) = leases.remove(path) {
        routes.0.lock().unwrap().remove(path);
        lease.scope.retire();
        lease.scope.join().await?;
    }
    Ok(())
}

impl Deployments<'_> {
    async fn refresh(
        &mut self,
        node: &Arc<RemoteActorSystem>,
        routes: &Routes,
        leases: &mut HashMap<String, Lease>,
    ) -> Result<()> {
        if !ray_connected(node).await {
            node.connect(&NodeAddr::tcp(RAY, ([127, 0, 0, 1], self.port).into()))
                .await?;
        }
        let states = match node.component_status(RAY, "/user/lk").await {
            Ok(states) => states,
            Err(error) if absent(&error) => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        let running: HashSet<_> = states
            .iter()
            .filter(|s| s.state == "running")
            .map(|s| &s.path)
            .collect();
        let retired: Vec<_> = self
            .paths
            .iter()
            .filter(|p| !leases.contains_key(*p) || !running.contains(*p))
            .cloned()
            .collect();
        for path in retired {
            withdraw(&path, routes, leases).await?;
            // A connection loss does not prove the component stopped. Obtain
            // an exact stop/absent receipt before allowing a new deployment.
            self.stop(node, &path).await?;
            emit(json!({"released":path}))?;
        }
        Ok(())
    }

    async fn mount(
        &mut self,
        node: &Arc<RemoteActorSystem>,
        room: &str,
        sid: &str,
        path: &str,
        policy: Option<&PolicyEndpoint>,
    ) -> Result<()> {
        match node.component_status(RAY, path).await {
            Err(error) if absent(&error) => (),
            Err(error) => return Err(error.into()),
            Ok(_) => return Err("deployment path already in use".into()),
        }
        let mut config = json!({"room":room, "publisher":self.publisher, "subscriber":self.subscriber, "track_sid":sid});
        if self.federation_port.is_some() && policy.is_none() {
            return Err("federated publication requires a room policy".into());
        }
        if let Some(endpoint) = policy {
            if endpoint.port == 0
                || !endpoint
                    .path
                    .strip_prefix("/user/lk-policy-")
                    .is_some_and(|suffix| {
                        suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
                    })
            {
                return Err("invalid room policy endpoint".into());
            }
            config["policy"] = serde_json::to_value(endpoint)?;
        }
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
        if node.deploy_connection_owned(RAY, component).await? != [path] {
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
    let mut ready = json!({"port": node.local_addr().ok_or("missing listener")?.port()});
    if let Some(port) = deployments.as_ref().and_then(|d| d.federation_port) {
        ready["federation_port"] = json!(port);
    }
    emit(ready)?;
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
        let item = match serde_json::from_str(&line)? {
            Request::Publication(item) => item,
            Request::Action(DirectoryAction::Refresh) => {
                let owned = deployments
                    .as_deref_mut()
                    .ok_or("refresh requires a managed directory")?;
                let ready = match owned.refresh(node, routes, leases).await {
                    Ok(()) => true,
                    Err(error) if retryable(error.as_ref()) => {
                        if !ray_connected(node).await {
                            for path in leases.keys().cloned().collect::<Vec<_>>() {
                                withdraw(&path, routes, leases).await?;
                            }
                        }
                        false
                    }
                    Err(error) => return Err(error),
                };
                emit(json!({"ready":ready}))?;
                continue;
            }
        };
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
                    if let Err(error) = owned
                        .mount(node, room, &item.sid, &path, item.policy.as_ref())
                        .await
                    {
                        if !retryable(error.as_ref()) {
                            return Err(error);
                        }
                        emit(json!({"retry":path}))?;
                        continue;
                    }
                }
                let target = node.remote_ref(&format!("parrot://{RAY}{path}"))?;
                let scope = Arc::new(RegistrationScope::default());
                routes
                    .0
                    .lock()
                    .unwrap()
                    .insert(path.clone(), (item.sid.clone(), target));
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
        } else {
            withdraw(&path, routes, leases).await?;
            if let Some(owned) = deployments.as_deref_mut() {
                if let Err(error) = owned.stop(node, &path).await {
                    if !retryable(error.as_ref()) {
                        return Err(error);
                    }
                    emit(json!({"retry":path}))?;
                    continue;
                }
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
    if matches!(
        args.first().map(String::as_str),
        Some("relay" | "subscribe")
    ) {
        return federation::command(&args).await;
    }
    let routes = Arc::new(Routes::default());
    let (args, federation_config) = match args.as_slice() {
        [base @ .., config] if base.len() == 6 && base[0] == "manage" => (base, Some(config)),
        args => (args, None),
    };
    let (mode, room, port, sid, mut deployments) = match args {
        [mode, room, port] if mode == "owner" || mode == "watch" => (mode, room, port, None, None),
        [mode, room, port, sid] if mode == "watch" => (mode, room, port, Some(sid), None),
        [mode, room, port, publisher, subscriber, uri] if mode == "manage" => (mode, room, port, None,
            Some(Deployments { publisher, subscriber, uri, paths: HashSet::new(), port: port.parse()?, federation_port: None })),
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
    let node = RemoteActorSystem::new(config, routes.clone())?;
    let public = match federation_config {
        Some(file) => Some(federation::listen(file, routes.clone()).await?),
        None => None,
    };
    let result = async {
        node.start().await?;
        if let (Some(public), Some(owned)) = (public.as_ref(), deployments.as_mut()) {
            owned.federation_port = Some(
                public
                    .local_addr()
                    .ok_or("missing federation listener")?
                    .port(),
            );
        }
        if mode == "watch" {
            watch(room, sid, port, &node).await
        } else {
            own(room, port, &node, &routes, deployments).await
        }
    }
    .await;
    let public_stop = if let Some(public) = public {
        public.shutdown().await
    } else {
        Ok(())
    };
    let node_stop = node.shutdown().await;
    result?;
    public_stop?;
    node_stop?;
    Ok(())
}
