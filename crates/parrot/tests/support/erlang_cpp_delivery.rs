// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use std::path::Path;

struct Forward(std::sync::Weak<RemoteActorSystem>);

impl Actor for Forward {
    type Config = EmptyConfig;
    type Context = ThreadContext<Self>;
    fn receive_message<'a>(
        &'a mut self,
        message: BoxedMessage,
        _: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            let system = self.0.upgrade().unwrap();
            system
                .remote_ref("parrot://cpp.test/user/ledger")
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Erlang sender BEAMs and a compiled C++ mTLS ledger receiver"]
async fn sender_to_callback() {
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
    let mut certs = tls_test_nodes(&[
        ("rust.test", "rust.test"),
        ("erlang.test", "erlang.test"),
        ("cpp.test", "cpp.test"),
    ])
    .into_iter();
    let mut config = RemoteConfig::tcp("rust.test", Some(([127, 0, 0, 1], 0).into()))
        .with_mtls(certs.next().unwrap(), []);
    config.extra_caps |= parrot_remote::handshake::caps::PB;
    config.actor_acl = Some(parrot_config::actor_acl::ActorAcl(
        [("/user/forward".into(), ["erlang.test".into()].into())].into(),
    ));
    let server = RemoteActorSystem::new(config, Arc::new(Lookup { facade })).unwrap();
    engine
        .spawn_at(
            Forward(Arc::downgrade(&server)),
            "/user/forward",
            None,
            ThreadActorConfig::default(),
        )
        .await
        .unwrap();
    server.start().await.unwrap();
    for (name, cert) in ["erlang", "cpp"].into_iter().zip(certs) {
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
        .join("../../interop/erlang/tests/run_cpp_delivery.py");
    let output = tokio::process::Command::new("python3")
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
