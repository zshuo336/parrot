// SPDX-License-Identifier: AGPL-3.0-only
use parrot_api::address::ActorRef;
use parrot_remote::{
    LocalLookup, RemoteActorSystem, RemoteConfig,
    bytes::Bytes,
    durable::{
        DurableEnvelope, DurableReceiver, InboxError, InboxHandle, InboxLimits, TransactionalInbox,
    },
    tls::TlsConfig,
};
use std::{fs, path::Path, sync::Arc};

const PATH: &str = "/user/counter";
struct Counter {
    inbox: InboxHandle,
    exit_after_commit: bool,
}

#[async_trait::async_trait]
impl DurableReceiver for Counter {
    async fn receive(&self, message: DurableEnvelope) -> Result<(), InboxError> {
        self.inbox.receive(message).await?;
        if self.exit_after_commit {
            // The real inbox committed, but ingress has not constructed the receipt.
            std::process::exit(86);
        }
        Ok(())
    }
}

struct Lookup(Arc<Counter>);
#[async_trait::async_trait]
impl LocalLookup for Lookup {
    async fn lookup(&self, _: &str) -> Option<Box<dyn ActorRef>> {
        None
    }
    fn durable_receiver(&self, path: &str) -> Option<Arc<dyn DurableReceiver>> {
        (path == PATH).then(|| self.0.clone() as Arc<dyn DurableReceiver>)
    }
}

pub(super) async fn open(dir: &Path) -> TransactionalInbox {
    TransactionalInbox::open(
        dir.join("inbox"),
        "rust.test",
        PATH,
        Bytes::from_static(&[0]),
        InboxLimits::default(),
        |state, message| {
            if message.type_key != "counter:add" || message.payload.len() != 1 {
                return Err("invalid counter message".into());
            }
            Ok(Bytes::from(vec![
                state[0]
                    .checked_add(message.payload[0])
                    .ok_or("counter overflow")?,
            ]))
        },
    )
    .await
    .unwrap()
}

pub(super) async fn peer(dir: &Path, exit_after_commit: bool) {
    let inbox = open(dir).await;
    let tls = TlsConfig {
        cert_pem: fs::read(dir.join("cert")).unwrap(),
        key_pem: fs::read(dir.join("key")).unwrap(),
        ca_pem: fs::read(dir.join("ca")).unwrap(),
    };
    let mut config =
        RemoteConfig::tcp("rust.test", Some("127.0.0.1:0".parse().unwrap())).with_mtls(tls, []);
    config.extra_caps = parrot_remote::handshake::caps::PB;
    let handle = inbox.handle();
    // On recovery, inspect persisted state before admitting any network request.
    assert_eq!(
        handle.snapshot().state.as_ref(),
        &[if exit_after_commit { 0 } else { 7 }]
    );
    let server = RemoteActorSystem::new(
        config,
        Arc::new(Lookup(Arc::new(Counter {
            inbox: handle,
            exit_after_commit,
        }))),
    )
    .unwrap();
    server.start().await.unwrap();
    fs::write(
        dir.join("port.tmp"),
        server.local_addr().unwrap().port().to_string(),
    )
    .unwrap();
    fs::rename(dir.join("port.tmp"), dir.join("port")).unwrap();
    std::future::pending::<()>().await;
}
