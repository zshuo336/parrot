// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::address::{ActorRef, BusinessDrain, BusinessReceipt};
use std::sync::Mutex;
use tokio::sync::mpsc;

struct Work {
    msg: BoxedMessage,
    reply: oneshot::Sender<ActorResult<BoxedMessage>>,
    receipt: BusinessReceipt,
}

#[derive(Debug, Clone)]
struct CustomRef {
    path: String,
    drain: BusinessDrain,
    expose_drain: bool,
    sender: Arc<Mutex<Option<mpsc::Sender<Work>>>>,
    increments: Arc<tokio::sync::watch::Sender<u64>>,
    release_increment: Arc<tokio::sync::Semaphore>,
}

impl CustomRef {
    fn submit(
        &self,
        msg: BoxedMessage,
    ) -> ActorResult<oneshot::Receiver<ActorResult<BoxedMessage>>> {
        let sender = self
            .sender
            .lock()
            .unwrap()
            .clone()
            .ok_or(ActorError::Stopped)?;
        let receipt = self.drain.admit()?;
        let (reply, rx) = oneshot::channel();
        match sender.try_send(Work {
            msg,
            reply,
            receipt,
        }) {
            Ok(()) => Ok(rx),
            Err(error) => {
                // The queue returned the work item; no worker can execute it.
                error.into_inner().receipt.complete();
                Err(ActorError::InternalError("custom queue unavailable".into()))
            }
        }
    }
}
impl ActorRef for CustomRef {
    fn business_drain(&self) -> Option<BusinessDrain> {
        self.expose_drain.then(|| self.drain.clone())
    }
    fn send(&self, msg: BoxedMessage) -> BoxedFuture<'_, ActorResult<BoxedMessage>> {
        Box::pin(async move { self.submit(msg)?.await.map_err(|_| ActorError::Stopped)? })
    }
    fn send_with_timeout(
        &self,
        msg: BoxedMessage,
        timeout: Option<Duration>,
    ) -> BoxedFuture<'_, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            match timeout {
                Some(budget) => tokio::time::timeout(budget, self.send(msg))
                    .await
                    .map_err(|_| ActorError::Timeout)?,
                None => self.send(msg).await,
            }
        })
    }
    fn deliver(&self, msg: BoxedMessage) -> BoxedFuture<'_, ActorResult<()>> {
        Box::pin(async move { self.submit(msg).map(drop) })
    }
    fn stop(&self) -> BoxedFuture<'_, ActorResult<()>> {
        Box::pin(async move {
            self.drain.seal();
            self.drain.wait().await?;
            self.sender.lock().unwrap().take();
            Ok(())
        })
    }
    fn is_alive(&self) -> BoxedFuture<'_, bool> {
        Box::pin(async { self.sender.lock().unwrap().is_some() })
    }
    fn path(&self) -> String {
        self.path.clone()
    }
    fn clone_boxed(&self) -> BoxedActorRef {
        Box::new(self.clone())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

static PUBLISHED: Mutex<Option<CustomRef>> = Mutex::new(None);

fn spawn(
    _: Arc<ThreadActorSystem>,
    path: String,
    config: Option<toml::Table>,
) -> BoxedFuture<'static, ActorResult<BoxedActorRef>> {
    Box::pin(async move {
        let (sender, mut receiver) = mpsc::channel::<Work>(4);
        let expose_drain = config
            .as_ref()
            .and_then(|table| table.get("expose_drain"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(true);
        let reference = CustomRef {
            path,
            expose_drain,
            drain: Default::default(),
            sender: Arc::new(Mutex::new(Some(sender))),
            increments: Arc::new(tokio::sync::watch::channel(0).0),
            release_increment: Arc::new(tokio::sync::Semaphore::new(0)),
        };
        let increments = reference.increments.clone();
        let release = reference.release_increment.clone();
        tokio::spawn(async move {
            while let Some(work) = receiver.recv().await {
                let result: ActorResult<BoxedMessage> = match work.msg.downcast::<Pause>() {
                    Ok(pause) => {
                        let _ = pause.entered.send(());
                        let _ = pause.release.await;
                        Ok(Box::new(NTotal(37)))
                    }
                    Err(msg) => match msg.downcast::<oneshot::Sender<u64>>() {
                        Ok(done) => {
                            let _ = done.send(43);
                            Ok(Box::new(NTotal(43)))
                        }
                        Err(msg) if msg.is::<NInc>() => {
                            increments
                                .send_modify(|sum| *sum += msg.downcast_ref::<NInc>().unwrap().0);
                            let _permit = release.acquire().await.unwrap();
                            Ok(Box::new(NTotal(*increments.borrow())))
                        }
                        Err(msg) if msg.is::<parrot::thread::envelope::ControlMessage>() => {
                            Ok(Box::new(NTotal(0)))
                        }
                        Err(_) => Err(ActorError::MessageHandlingError("unknown message".into())),
                    },
                };
                let _ = work.reply.send(result);
                work.receipt.complete();
            }
        });
        *PUBLISHED.lock().unwrap() = Some(reference.clone());
        Ok(parrot_app::host::shared_actor_ref(Arc::new(reference)))
    })
}

pub(super) async fn verify_reply_loss(
    node: &RunningNode,
    observer: &Arc<RemoteActorSystem>,
    client: &Arc<RemoteActorSystem>,
    source: &NodeAddr,
    args: &[OsString],
    manifest: &std::path::Path,
) {
    std::fs::write(
        manifest,
        r#"
name = "wire-receipt-retirement"
version = "1.0.0"
[[components]]
name = "custom"
engine = "parrot"
placement = { role = "primary" }
artifact = { Props = { factory = "contract.custom" } }
[[components]]
name = "reader"
engine = "parrot"
deps = ["custom"]
placement = { role = "secondary" }
artifact = { Props = { factory = "deploy.echo" } }
[[wiring]]
from = "reader:/user/count"
to = "custom:/user/custom"
qos = "lan"
"#,
    )
    .unwrap();
    manifest_wiring::deploy(args).await.unwrap();
    let reference = PUBLISHED.lock().unwrap().take().unwrap();
    let mut increments = reference.increments.subscribe();
    let reader = observer.component_peer("second-node.test").unwrap();
    let address = reader
        .resolve_instance(
            ComponentDeploy {
                name: "reader".into(),
                version: "1.0.0".into(),
                instances: AdminInstancePolicy::Singleton,
                artifact: AdminArtifactRef::Props {
                    factory: "deploy.echo".into(),
                },
                config: None,
            },
            "/wiring/reader/count",
        )
        .await
        .unwrap();
    let alias = address.connect(client).unwrap();
    let pending =
        tokio::spawn(async move { alias.tell(Box::new(NInc(5)), Duration::from_secs(10)).await });
    tokio::time::timeout(Duration::from_secs(5), increments.wait_for(|v| *v == 5))
        .await
        .unwrap()
        .unwrap();
    let links = node.remote.links_snapshot().await;
    for (_, link, _) in links.iter().filter(|(id, _, _)| id == "second-node.test") {
        link.close();
        link.closed().await;
    }
    assert!(pending.await.unwrap().is_err());
    node.remote.connect(source).await.unwrap();
    let mut retire = args.to_vec();
    retire[0] = "retire".into();
    let err = manifest_wiring::deploy(&retire).await.unwrap_err();
    assert!(
        err.contains("forwarding retirement deadline expired"),
        "{err}"
    );
    let primary = observer.component_peer("tree.test").unwrap();
    for (peer, path) in [(&reader, "/user/reader"), (&primary, "/user/custom")] {
        let rows = peer.status(path).await.unwrap();
        assert!(
            matches!(rows.as_slice(), [row] if row.state == "forwarding_sealed" || row.state == "draining"),
            "{rows:?}"
        );
    }
    reference.release_increment.add_permits(1);
    manifest_wiring::deploy(&retire).await.unwrap();
    for (peer, path) in [(&reader, "/user/reader"), (&primary, "/user/custom")] {
        assert!(matches!(
            peer.status(path).await,
            Err(parrot_remote::RemoteError::AdminRejected {
                code: parrot_remote::admin_v2::v2_err::COMPONENT_NOT_FOUND,
                ..
            })
        ));
    }
    assert_eq!(*increments.borrow(), 5);
    println!("lost forwarding receipt recovered after reconnection; CLI retired both generations; increment applied once");
}
parrot_api::message::inventory::submit! {
    parrot_app::host::ThreadPropsFactory { name: "contract.custom", spawn }
}

pub(super) async fn verify(
    observer: &Arc<RemoteActorSystem>,
    args: &[OsString],
    manifest: &std::path::Path,
) {
    std::fs::write(
        manifest,
        r#"
name = "custom-retirement"
version = "1.0.0"
[[components]]
name = "custom"
engine = "parrot"
placement = { role = "primary" }
artifact = { Props = { factory = "contract.custom" } }
[[components]]
name = "reader"
deps = ["custom"]
engine = "parrot"
placement = { role = "secondary" }
artifact = { Props = { factory = "deploy.echo" } }
"#,
    )
    .unwrap();
    manifest_wiring::deploy(args).await.unwrap();
    let reference = PUBLISHED.lock().unwrap().take().unwrap();
    let (entered, started) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    let held = reference.clone();
    let caller = tokio::spawn(async move {
        held.send_with_timeout(
            Box::new(Pause {
                entered,
                release: resume,
            }),
            Some(Duration::from_millis(150)),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(3), started)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(caller.await.unwrap(), Err(ActorError::Timeout)));
    let (queued, mut done) = oneshot::channel::<u64>();
    reference.deliver(Box::new(queued)).await.unwrap();
    let mut retire = args.to_vec();
    retire[0] = "retire".into();
    let error = manifest_wiring::deploy(&retire).await.unwrap_err();
    assert!(
        error.contains("root retirement deadline expired for /user/custom"),
        "{error}"
    );
    let participants = [
        ("tree.test", "/user/custom"),
        ("second-node.test", "/user/reader"),
    ];
    for (host, path) in participants {
        let states = observer
            .component_peer(host)
            .unwrap()
            .status(path)
            .await
            .unwrap();
        assert!(
            matches!(states.as_slice(), [row] if row.state=="draining"),
            "{states:?}"
        );
    }
    assert!(matches!(
        reference.deliver(Box::new(())).await,
        Err(ActorError::Stopped)
    ));
    assert!(matches!(
        done.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    release.send(()).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), done)
            .await
            .unwrap()
            .unwrap(),
        43
    );
    manifest_wiring::deploy(&retire).await.unwrap();
    for (host, path) in participants {
        assert!(matches!(
            observer.component_peer(host).unwrap().status(path).await,
            Err(parrot_remote::RemoteError::AdminRejected {
                code: parrot_remote::admin_v2::v2_err::COMPONENT_NOT_FOUND,
                ..
            })
        ));
    }
    println!(
        "custom worker outlived timed out caller; queued tell returned 43; both hosts retired"
    );
    std::fs::write(
        manifest,
        r#"
name = "custom-unsupported"
version = "1.0.0"
[[components]]
name = "opaque"
engine = "parrot"
placement = { role = "primary" }
artifact = { Props = { factory = "contract.custom" } }
config = { expose_drain = false }
"#,
    )
    .unwrap();
    manifest_wiring::deploy(args).await.unwrap();
    let opaque = PUBLISHED.lock().unwrap().take().unwrap();
    assert!(opaque
        .send(Box::new(
            parrot::thread::envelope::ControlMessage::HealthCheck
        ))
        .await
        .is_ok());
    manifest_wiring::deploy(&retire)
        .await
        .expect_err("unsupported singleton retirement must not report success");
    assert!(opaque.is_alive().await);
    observer
        .stop_component("tree.test", "/user/opaque")
        .await
        .unwrap();
}
