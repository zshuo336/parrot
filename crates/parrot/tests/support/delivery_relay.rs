// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use std::path::Path;

struct Forward {
    server: std::sync::Weak<RemoteActorSystem>,
    destination: String,
}

impl Actor for Forward {
    type Config = EmptyConfig;
    type Context = ThreadContext<Self>;
    fn receive_message<'a>(
        &'a mut self,
        message: BoxedMessage,
        _: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            let system = self.server.upgrade().unwrap();
            system
                .remote_ref(&self.destination)
                .unwrap()
                .for_forwarding()
                .deliver_with_ack(message, Duration::from_secs(5))
                .await?;
            Ok(Box::new(()) as BoxedMessage)
        })
    }
    fn state(&self) -> parrot_api::actor::ActorState {
        parrot_api::actor::ActorState::Running
    }
}

pub(super) async fn run(sender: &str, receiver: &str, program: &str, script: &str) {
    let root = tempfile::tempdir().unwrap();
    let facade = Arc::new(
        ParrotActorSystem::new(ActorSystemConfig::default())
            .await
            .unwrap(),
    );
    let engine = ThreadActorSystem::shared(Default::default());
    facade
        .register_thread_system("eng".into(), engine.clone(), true)
        .await
        .unwrap();
    let sender_node = format!("{sender}.test");
    let receiver_node = format!("{receiver}.test");
    let mut certs = tls_test_nodes(&[
        ("rust.test", "rust.test"),
        (&sender_node, &sender_node),
        (&receiver_node, &receiver_node),
    ])
    .into_iter();
    let mut config = RemoteConfig::tcp("rust.test", Some(([127, 0, 0, 1], 0).into()))
        .with_mtls(certs.next().unwrap(), []);
    config.extra_caps |= parrot_remote::handshake::caps::PB;
    config.actor_acl = Some(parrot_config::actor_acl::ActorAcl(
        [("/user/forward".into(), [sender_node].into())].into(),
    ));
    let server = RemoteActorSystem::new(config, Arc::new(Lookup { facade })).unwrap();
    engine
        .spawn_at(
            Forward {
                server: Arc::downgrade(&server),
                destination: format!("parrot://{receiver_node}/user/ledger"),
            },
            "/user/forward",
            None,
            ThreadActorConfig {
                // A downstream rejection completes that call without retiring the relay.
                supervisor_strategy: Some(parrot::thread::config::SupervisorStrategy::Resume),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    server.start().await.unwrap();
    for (name, cert) in [sender, receiver].into_iter().zip(certs) {
        let dir = root.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        for (file, data) in [
            ("ca.pem", cert.ca_pem),
            ("cert.pem", cert.cert_pem),
            ("key.pem", cert.key_pem),
        ] {
            std::fs::write(dir.join(file), data).unwrap();
        }
    }
    let driver = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../interop")
        .join(script);
    let output = tokio::process::Command::new(program)
        .arg(driver)
        .arg(server.local_addr().unwrap().port().to_string())
        .arg(root.path())
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    server.shutdown().await.unwrap();
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
