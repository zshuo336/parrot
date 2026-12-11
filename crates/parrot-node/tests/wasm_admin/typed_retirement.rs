// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot::typed_context::{TypedContext, TypedContextExt};
use parrot_api::{
    typed::{ParrotMsgVariant, ParrotTypedDispatch},
    typed_channel::TypedActorRef,
    Message,
};

struct Worker;
enum Op {
    Spawn(oneshot::Sender<TypedActorRef<Worker, Op>>),
    Pause(Pause),
    Record(oneshot::Sender<u64>),
}
impl Message for Op {
    type Result = u64;
}
impl ParrotMsgVariant<Worker> for Op {
    fn inject(value: Self) -> Self {
        value
    }
    fn extract(value: u64) -> ActorResult<u64> {
        Ok(value)
    }
}
impl ParrotTypedDispatch for Worker {
    type Msg = Op;
    type Reply = u64;
    fn dispatch(&mut self, _: Op) -> BoxedFuture<'_, ActorResult<u64>> {
        unreachable!("managed typed actor requires its context")
    }
    fn dispatch_with_context<'a>(
        &'a mut self,
        msg: Op,
        ctx: &'a TypedContext,
    ) -> BoxedFuture<'a, ActorResult<u64>> {
        Box::pin(async move {
            match msg {
                Op::Spawn(reply) => {
                    let child = ctx.spawn_typed_child::<_, Op>(Worker).await?;
                    assert!(reply.send(child).is_ok());
                }
                Op::Pause(gate) => {
                    gate.entered.send(()).unwrap();
                    gate.release.await.unwrap();
                    assert!(matches!(
                        ctx.spawn_typed_child::<_, Op>(Worker).await,
                        Err(ActorError::Stopped)
                    ));
                }
                Op::Record(reply) => {
                    reply.send(41).unwrap();
                }
            }
            Ok(37)
        })
    }
}

fn spawn(
    engine: Arc<ThreadActorSystem>,
    path: String,
    _: Option<toml::Table>,
) -> BoxedFuture<'static, ActorResult<BoxedActorRef>> {
    Box::pin(async move {
        Ok(engine
            .spawn_typed_factory::<_, Op, _>(|| Worker, &path)
            .await?
            .into_dyn())
    })
}
parrot_api::message::inventory::submit! {
    parrot_app::host::ThreadPropsFactory { name: "contract.typed", spawn }
}

pub(super) async fn verify(
    node: &RunningNode,
    observer: &Arc<RemoteActorSystem>,
    retire: &[OsString],
) {
    let root = node.thread.get_actor_ref("/user/home").unwrap();
    let (send_child, child) = oneshot::channel();
    root.send(Box::new(Op::Spawn(send_child))).await.unwrap();
    let child = child.await.unwrap();
    let (entered, started) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    let held = child.clone();
    let pending = tokio::spawn(async move {
        held.ask_unbounded(Op::Pause(Pause {
            entered,
            release: resume,
        }))
        .await
    });
    tokio::time::timeout(Duration::from_secs(3), started)
        .await
        .unwrap()
        .unwrap();
    let (record, mut recorded) = oneshot::channel();
    child.tell(Op::Record(record)).await.unwrap();
    let failure = manifest_wiring::deploy(retire).await.unwrap_err();
    assert!(
        failure.contains("root retirement deadline expired for /user/home"),
        "{failure}"
    );
    for (host, path) in [
        ("tree.test", "/user/home"),
        ("tree.test", "/user/tree"),
        ("second-node.test", "/user/reader"),
    ] {
        let states = observer
            .component_peer(host)
            .unwrap()
            .status(path)
            .await
            .unwrap();
        assert!(
            matches!(states.as_slice(), [row] if row.state == "draining"),
            "{states:?}"
        );
    }
    assert!(matches!(
        child.tell(Op::Record(oneshot::channel().0)).await,
        Err(ActorError::Stopped)
    ));
    assert!(matches!(
        root.deliver(Box::new(Op::Record(oneshot::channel().0)))
            .await,
        Err(ActorError::Stopped)
    ));
    assert!(matches!(
        recorded.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    release.send(()).unwrap();
    assert_eq!(pending.await.unwrap().unwrap(), 37);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), recorded)
            .await
            .unwrap()
            .unwrap(),
        41
    );
    manifest_wiring::deploy(retire).await.unwrap();
    for (host, path) in [
        ("tree.test", "/user/home"),
        ("tree.test", "/user/tree"),
        ("second-node.test", "/user/reader"),
    ] {
        assert!(matches!(
            observer.component_peer(host).unwrap().status(path).await,
            Err(parrot_remote::RemoteError::AdminRejected {
                code: parrot_remote::admin_v2::v2_err::COMPONENT_NOT_FOUND,
                ..
            })
        ));
    }
    println!("typed child returned 37; queued message returned 41; retry retired all roots");
}
