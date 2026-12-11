// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_node::singleton::SingletonCommandState;
use std::sync::atomic::AtomicBool;

pub(super) struct Account {
    pub entity: SingletonEntity,
    pub directory: OwnershipClusterClient,
    pub hold: Arc<AtomicBool>,
    pub drops: Arc<AtomicUsize>,
}
impl Drop for Account {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}
pub(super) fn check_unpolled(entity: &SingletonEntity) {
    struct Payload(Arc<AtomicBool>);
    impl Drop for Payload {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
            panic!("unpolled callback was dropped");
        }
    }
    let dropped = Arc::new(AtomicBool::new(false));
    let payload = Payload(dropped.clone());
    drop(entity.apply_command(1, "unpolled", b"", WAIT, move |_| {
        let _keep = &payload;
        panic!("an unpolled transition executed")
    }));
    assert!(dropped.load(Ordering::SeqCst));
}
fn balance(bytes: &[u8]) -> u64 {
    if bytes.is_empty() {
        0
    } else {
        u64::from_be_bytes(bytes.try_into().unwrap())
    }
}
async fn persisted(directory: &OwnershipClusterClient) -> (Option<u64>, u64) {
    let OwnershipStatus::Applied {
        outcome: OwnershipOutcome::ValueObserved { value, .. },
        ..
    } = directory.read_value(PATH, WAIT).await.unwrap()
    else {
        panic!("missing Directory observation")
    };
    (
        value.as_ref().map(|v| v.revision),
        balance(
            SingletonCommandState::from_value(value.as_ref())
                .unwrap()
                .value(),
        ),
    )
}
impl Actor for Account {
    type Context = dyn ActorContext;
    type Config = Box<dyn Any + Send>;
    fn state(&self) -> ActorState {
        ActorState::Running
    }
    fn receive_message<'a>(
        &'a mut self,
        msg: BoxedMessage,
        _: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            let reply = if let Some(NPut(id, amount)) = msg.downcast_ref::<NPut>() {
                let op = |state: &[u8]| {
                    let new = balance(state) + amount.parse::<u64>().unwrap();
                    let mut reply = format!("{}:{new}", self.entity.epoch()).into_bytes();
                    if id.starts_with("large") {
                        reply.resize(2800, b' ');
                    }
                    Ok((new.to_be_bytes().to_vec(), reply))
                };
                let window = if id == "later" { 2 } else { 1 };
                let apply = || {
                    self.entity
                        .apply_command(window, id, amount.as_bytes(), WAIT, op)
                };
                let reply = if id == "concurrent" {
                    let (a, b, c) = tokio::try_join!(apply(), apply(), apply())?;
                    assert_eq!(a, b);
                    assert_eq!(b, c);
                    a
                } else {
                    apply().await?
                };
                if self.hold.swap(false, Ordering::SeqCst) {
                    println!("COMMITTED_BEFORE_REPLY {}", String::from_utf8_lossy(&reply));
                    std::future::pending::<()>().await;
                }
                String::from_utf8(reply).unwrap().trim_end().to_owned()
            } else {
                let key = msg.downcast::<NGet>().unwrap().0;
                if key == "retire" {
                    self.entity.retire_commands(1, WAIT).await?;
                }
                format!(
                    "{}:{}",
                    self.entity.epoch(),
                    persisted(&self.directory).await.1
                )
            };
            Ok(Box::new(NGot(Some(reply))) as BoxedMessage)
        })
    }
}
pub(super) async fn credit(
    entry: &dyn ActorRef,
    id: &str,
    amount: &str,
) -> ActorResult<(u64, u64)> {
    Ok(decode(
        entry
            .send_with_timeout(Box::new(NPut(id.into(), amount.into())), Some(WAIT))
            .await?,
    ))
}
pub(super) async fn restored(entry: &dyn ActorRef, previous: u64, expected: u64) -> u64 {
    tokio::time::timeout(Duration::from_secs(13), async {
        loop {
            if let Ok((e, n)) = read(entry).await {
                assert!(e > previous);
                assert_eq!(n, expected);
                break e;
            }
            tokio::time::sleep(Duration::from_millis(35)).await;
        }
    })
    .await
    .expect("business route did not recover")
}
pub(super) async fn replay(
    entry: &dyn ActorRef,
    processes: &mut [Business],
    owner: usize,
    directory: &OwnershipClusterClient,
    restart: impl std::future::Future<Output = Business>,
    remote: &Arc<RemoteActorSystem>,
    original: &NodeAddr,
) -> u64 {
    let standby = 1 - owner;
    processes[owner].cmd("hold").await;
    processes[owner].line("HOLD_ARMED").await;
    let first = entry.clone_boxed();
    let pending = tokio::spawn(async move { credit(first.as_ref(), "initial", "7").await });
    let original_reply = processes[owner].line("COMMITTED_BEFORE_REPLY ").await;
    let (epoch, amount) = original_reply
        .split_whitespace()
        .nth(1)
        .unwrap()
        .split_once(':')
        .unwrap();
    let old = (epoch.parse().unwrap(), amount.parse().unwrap());
    let committed = persisted(directory).await;
    assert_eq!(committed.1, 7);
    processes[owner].child.kill().await.unwrap();
    assert!(tokio::time::timeout(WAIT, pending)
        .await
        .unwrap()
        .unwrap()
        .is_err());
    let next = restored(entry, old.0, 7).await;
    let replay = credit(entry, "initial", "7").await.unwrap();
    assert_eq!(
        persisted(directory).await.1,
        7,
        "replay changed committed balance"
    );
    assert_eq!(replay, old);
    let conflict = credit(entry, "initial", "8").await.unwrap_err();
    assert!(
        conflict.to_string().contains("business identity conflict"),
        "{conflict}"
    );
    assert_eq!(persisted(directory).await, committed);
    assert_eq!(credit(entry, "concurrent", "3").await.unwrap(), (next, 10));
    assert_eq!(credit(entry, "initial", "7").await.unwrap(), old);
    assert_eq!(credit(entry, "large-a", "2").await.unwrap(), (next, 12));
    let at_capacity = persisted(directory).await;
    let full = credit(entry, "large-b", "99").await.unwrap_err();
    assert!(full.to_string().contains("capacity exhausted"), "{full}");
    assert_eq!(persisted(directory).await, at_capacity);
    processes[owner] = restart.await;
    remote.connect(original).await.unwrap();
    let restarted = remote
        .remote_ref(&format!("parrot://{}{PATH}", original.node_id))
        .unwrap();
    processes[standby].child.kill().await.unwrap();
    let third = restored(&restarted, next, 12).await;
    assert_eq!(credit(&restarted, "initial", "7").await.unwrap(), old);
    assert_eq!(persisted(directory).await, at_capacity);
    assert_eq!(
        decode(
            restarted
                .send(Box::new(NGet("retire".into())))
                .await
                .unwrap()
        ),
        (third, 12)
    );
    for id in ["initial", "never-seen"] {
        let err = credit(&restarted, id, "7").await.unwrap_err();
        assert!(err.to_string().contains("business window retired"), "{err}");
    }
    assert_eq!(credit(&restarted, "later", "5").await.unwrap(), (third, 17));
    assert_eq!(persisted(directory).await.1, 17);
    processes[owner].cmd("stop").await;
    assert!(tokio::time::timeout(WAIT, processes[owner].child.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    eprintln!("lost_reply balance=7 original_epoch={} successor_epoch={next} concurrent=10 capacity_balance=12 restart_epoch={third} retired=rejected final=17",old.0);
    third
}
