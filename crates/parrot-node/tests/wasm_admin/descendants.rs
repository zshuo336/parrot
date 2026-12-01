// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot::thread::{context::ThreadContext, system::ThreadActorSystem};
use parrot_api::{
    actor::{Actor, ActorState, EmptyConfig},
    errors::ActorError,
    types::{ActorResult, BoxedFuture, BoxedMessage},
};
use parrot_node::{
    configuration::NodeSettings, runtime::RunningNode, CounterActor, NGetTotal, NInc, NTotal,
};
use std::ffi::OsString;

struct Tree;
impl Actor for Tree {
    type Config = EmptyConfig;
    type Context = ThreadContext<Self>;
    fn receive_message<'a>(
        &'a mut self,
        msg: BoxedMessage,
        ctx: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            if msg.is::<NGetTotal>() {
                ctx.spawn_named_child_factory("branch", || Tree).await?;
            } else if msg.is::<NInc>() {
                ctx.spawn_named_child_factory("leaf", CounterActor::default)
                    .await?;
            } else {
                return Err(ActorError::MessageHandlingError(
                    "unknown tree command".into(),
                ));
            }
            Ok(Box::new(NTotal(0)) as BoxedMessage)
        })
    }
    fn state(&self) -> ActorState {
        ActorState::Running
    }
}

fn spawn_tree(
    engine: Arc<ThreadActorSystem>,
    path: String,
    _: Option<toml::Table>,
) -> BoxedFuture<'static, ActorResult<BoxedActorRef>> {
    Box::pin(async move {
        let actor = engine
            .spawn_at(Tree, &path, None, Default::default())
            .await
            .map_err(|e| ActorError::InitializationError(e.to_string()))?;
        Ok(Box::new(actor) as BoxedActorRef)
    })
}
parrot_api::message::inventory::submit! {
    parrot_app::host::ThreadPropsFactory { name: "contract.tree", spawn: spawn_tree }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn manifest_targets_only_current_owned_descendants() {
    use parrot_remote::component_instance::ComponentInstance;
    const LEAF: &str = "/user/tree/branch/leaf";
    let temp = Temp::new();
    let issue = issue_credentials(&temp);
    issue("tree.test");
    issue("second-node.test");
    issue("deploy.test");
    let ordinary = issue("ordinary.test");
    let config = |id: &str| {
        format!(
            r#"
[remote.node]
node_id = "{id}"
scheme = "tcp"
bind = "127.0.0.1:0"
[remote.security]
mode = "mtls"
cert_path = "{base}/{id}.crt"
key_path = "{base}/{id}.key"
ca_path = "{base}/ca.pem"
"#,
            base = temp.0.display()
        )
    };
    let host_config = temp.0.join("node.toml");
    std::fs::write(&host_config, format!("{}\n[remote.security.actor_acl]\n\"/wiring/home/count\" = [\"ordinary.test\"]\n\"{LEAF}\" = [\"tree.test\",\"second-node.test\"]\n",config("tree.test"))).unwrap();
    let settings = NodeSettings::from_environment(|key| match key {
        "PARROT_CONFIG" => Some(host_config.clone().into_os_string()),
        "PARROT_ACTORS" => Some("".into()),
        "PARROT_ADMIN_NODES" => Some("deploy.test".into()),
        _ => None,
    })
    .unwrap();
    let node = RunningNode::start(&settings).await.unwrap();
    let endpoint = node.remote.local_addr().unwrap();
    let (mut source, source_addr) = start_node(
        &temp,
        "second-node.test",
        "tcp",
        Some(&NodeAddr::tcp("tree.test", endpoint)),
    )
    .await;
    let client = RemoteActorSystem::new(
        RemoteConfig::tcp("ordinary.test", None).with_mtls(ordinary, []),
        Arc::new(Empty),
    )
    .unwrap();
    client.start().await.unwrap();
    client
        .connect(&NodeAddr::tcp("tree.test", endpoint))
        .await
        .unwrap();
    let controller = temp.0.join("controller.toml");
    client.connect(&source_addr).await.unwrap();
    std::fs::write(
        &controller,
        config("deploy.test").replace(
            "[remote.security]",
            &format!("seeds = [\"tcp://tree.test@{endpoint}\", \"tcp://second-node.test@{}\"]\n[remote.security]", source_addr.addr),
        ),
    )
    .unwrap();
    let inventory = temp.0.join("inventory.toml");
    std::fs::write(
        &inventory,
        "[\"tree.test\"]\nengine = 'parrot'\nrole = 'primary'\nrealm = ''\nlabels = []\n[\"second-node.test\"]\nengine = 'parrot'\nrole = 'secondary'\nrealm = ''\nlabels = []\n",
    )
    .unwrap();
    let manifest = temp.0.join("tree.toml");
    let initial = r#"
name = "owned-tree"
version = "1.0.0"
[[components]]
name = "tree"
engine = "parrot"
placement = { role = "primary" }
artifact = { Props = { factory = "contract.tree" } }
[[components]]
name = "home"
engine = "parrot"
placement = { role = "primary" }
artifact = { Props = { factory = "deploy.echo" } }
[[components]]
name = "reader"
engine = "parrot"
placement = { role = "secondary" }
artifact = { Props = { factory = "deploy.echo" } }
"#;
    std::fs::write(&manifest, initial).unwrap();
    let args: [OsString; 7] = [
        "deploy".into(),
        "--config".into(),
        controller.into_os_string(),
        "--inventory".into(),
        inventory.into_os_string(),
        "--manifest".into(),
        manifest.clone().into_os_string(),
    ];
    let wired = format!(
        "{initial}\n[[wiring]]\nfrom = 'reader:/user/count'\nto = 'tree:{LEAF}'\nqos = 'lan'\n[[wiring]]\nfrom = 'home:/user/count'\nto = 'tree:{LEAF}'\nqos = 'lan'\n"
    );
    #[cfg(unix)]
    let publish = {
        let mut stage = args.to_vec();
        let journal = temp.0.join("descendant-journal");
        std::fs::create_dir(&journal).unwrap();
        std::fs::write(&manifest, &wired).unwrap();
        stage.extend(["--journal".into(), journal.into_os_string()]);
        stage[0] = "stage".into();
        manifest_wiring::deploy(&stage).await.unwrap();
        stage[0] = "activate".into();
        stage
    };
    #[cfg(not(unix))]
    let publish = {
        manifest_wiring::deploy(&args).await.unwrap();
        args.to_vec()
    };
    #[cfg(unix)]
    super::recovery::exercise(&args, &temp.0, &node).await;
    node.thread
        .get_actor_ref("/user/tree")
        .unwrap()
        .send(Box::new(NGetTotal))
        .await
        .unwrap();
    let branch = node.thread.get_actor_ref("/user/tree/branch").unwrap();
    branch.send(Box::new(NInc(1))).await.unwrap();
    std::fs::write(&manifest, &wired).unwrap();

    // The library CLI fallback returns no printed receipt. Resolve the installed
    // binding with the same controller through the public SDK in that mode.
    let bindings = || async {
        if let Some(receipts) = manifest_wiring::deploy(&publish).await.unwrap() {
            return receipts;
        }
        let admin = RemoteActorSystem::new(
            RemoteConfig::tcp("deploy.test", None).with_mtls(issue("deploy.test"), []),
            Arc::new(Empty),
        )
        .unwrap();
        admin.start().await.unwrap();
        admin.connect(&source_addr).await.unwrap();
        admin
            .connect(&NodeAddr::tcp("tree.test", endpoint))
            .await
            .unwrap();
        let supervisor = parrot_app::orchestrator::AppSupervisor::new(
            parrot_app::AppManifest::from_toml(&std::fs::read_to_string(&manifest).unwrap())
                .unwrap(),
            Arc::new(parrot_app::orchestrator::MemStateStore::default()),
            Arc::new(parrot_app::orchestrator::SystemClock),
        )
        .unwrap();
        let (_, addresses) = {
            let mut supervisor = supervisor;
            supervisor
                .reconcile_remote_with_wiring(
                    &admin,
                    &toml::from_str(&std::fs::read_to_string(&args[4]).unwrap()).unwrap(),
                )
                .await
                .unwrap()
        };
        admin.shutdown().await.unwrap();
        addresses
    };
    let read = |reference: ComponentInstance| async move {
        reference
            .ask(Box::new(NGetTotal), Duration::from_secs(3))
            .await
            .map(|m| m.downcast::<NTotal>().unwrap().0)
    };
    let first = bindings().await;
    let old = first["reader:/user/count"].connect(&client).unwrap();
    let local = first["home:/user/count"].connect(&client).unwrap();
    assert_eq!(first["reader:/user/count"].node, "second-node.test");
    assert_eq!(first["home:/user/count"].node, "tree.test");
    old.tell(Box::new(NInc(23)), Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(read(old.clone()).await.unwrap(), 23);
    assert_eq!(read(local.clone()).await.unwrap(), 23);
    node.thread.stop_actor(LEAF).await.unwrap();
    let unrelated = node
        .thread
        .spawn_at(CounterActor::default(), LEAF, None, Default::default())
        .await
        .unwrap();
    assert!(matches!(
        read(old.clone()).await,
        Err(ActorError::ActorNotFound(_))
    ));
    let failure = manifest_wiring::deploy(&args).await.unwrap_err();
    assert!(
        failure.contains("resolve tree:/user/tree/branch/leaf"),
        "{failure}"
    );
    assert_eq!(
        unrelated
            .ask(Box::new(NGetTotal))
            .await
            .unwrap()
            .downcast::<NTotal>()
            .unwrap()
            .0,
        0
    );
    node.thread.stop_actor(LEAF).await.unwrap();
    branch.send(Box::new(NInc(1))).await.unwrap();
    assert!(matches!(
        read(local).await,
        Err(ActorError::ActorNotFound(_))
    ));
    assert!(matches!(
        old.tell(Box::new(NInc(7)), Duration::from_secs(3)).await,
        Err(ActorError::ActorNotFound(_))
    ));
    let next = bindings().await;
    for (name, address) in next {
        assert_ne!(first[&name], address);
        assert_eq!(read(address.connect(&client).unwrap()).await.unwrap(), 0);
    }
    client.shutdown().await.unwrap();
    stop_node(&mut source, "descendant source").await;
    node.shutdown().await.unwrap();
}
