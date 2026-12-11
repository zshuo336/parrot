// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::{mirror::MirrorPlaybackCommand, tls::TlsConfig};
use tokio::{
    io::{copy, AsyncReadExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};

pub(super) async fn lose_step_reply(
    dir: &Path,
    source: &NodeAddr,
    scope: &MirrorPlaybackScope,
    tls: TlsConfig,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let route = NodeAddr::tcp(&source.node_id, listener.local_addr().unwrap());
    let endpoint = source.addr;
    let (hold, hold_request) = oneshot::channel();
    let (armed, ready) = oneshot::channel();
    let (returned, response_bytes) = oneshot::channel();
    let (disconnect, closed) = oneshot::channel();
    let relay = tokio::spawn(async move {
        let (mut downstream, _) = listener.accept().await.unwrap();
        let mut upstream = TcpStream::connect(endpoint).await.unwrap();
        let (mut requests, mut replies) = downstream.split();
        let (mut from_node, mut to_node) = upstream.split();
        let withhold_reply = async {
            tokio::select! {
                done = copy(&mut from_node, &mut replies) => panic!("premature EOF: {done:?}"),
                Ok(()) = hold_request => {}
            }
            armed.send(()).unwrap();
            let n = from_node.read(&mut [0; 1024]).await.unwrap();
            assert!(n > 0);
            returned.send(()).unwrap();
            closed.await.unwrap();
        };
        tokio::select! {
            done = copy(&mut requests, &mut to_node) => panic!("premature EOF: {done:?}"),
            () = withhold_reply => {}
        }
    });
    let admin = RemoteActorSystem::new(
        RemoteConfig::tcp("deploy.test", None).with_mtls(tls, []),
        Arc::new(Empty),
    )
    .unwrap();
    admin.start().await.unwrap();
    admin.connect(&route).await.unwrap();
    hold.send(()).unwrap();
    tokio::time::timeout(LIMIT, ready).await.unwrap().unwrap();
    let request = MirrorControl::SourcePlayback {
        scope: scope.clone(),
        command: MirrorPlaybackCommand::Step,
        expected_released: Some(0),
    };
    let call = tokio::spawn({
        let admin = admin.clone();
        async move { admin.control_mirror(SOURCE, request).await }
    });
    tokio::time::timeout(LIMIT, response_bytes)
        .await
        .unwrap()
        .unwrap();
    wait_ledger(dir, "2\n").await;
    assert!(
        !call.is_finished(),
        "step returned despite the blocked response"
    );
    disconnect.send(()).unwrap();
    relay.await.unwrap();
    let error = tokio::time::timeout(LIMIT, call)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    eprintln!(
        "withheld return traffic; shadow committed 2 before disconnect; step caller: {error}"
    );
    assert!(
        matches!(&error, parrot_remote::RemoteError::UnknownNode(name) if name == SOURCE)
            || matches!(error, parrot_remote::RemoteError::Transport(_)),
        "{error}"
    );
    admin.shutdown().await.unwrap();
}
