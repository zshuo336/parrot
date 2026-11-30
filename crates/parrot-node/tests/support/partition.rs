// SPDX-License-Identifier: AGPL-3.0-only
use parrot_remote::NodeAddr;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinSet,
};

// Each relay forwards encrypted bytes to one listener. Changing the switch
// closes existing streams and gates new connections in both directions.
pub(crate) async fn relay(member: &NodeAddr, mut split: watch::Receiver<bool>) -> NodeAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let route = NodeAddr::tcp(&member.node_id, listener.local_addr().unwrap());
    let endpoint = member.addr;
    tokio::spawn(async move {
        let mut streams = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                changed = split.changed() => {
                    if changed.is_err() { break; }
                    streams.shutdown().await;
                }
                Some(result) = streams.join_next() => { result.unwrap(); }
                accepted = listener.accept() => {
                    let (mut downstream, _) = accepted.unwrap();
                    if *split.borrow() { continue; }
                    streams.spawn(async move {
                        if let Ok(mut upstream) = TcpStream::connect(endpoint).await {
                            let _ = tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await;
                        }
                    });
                }
            }
        }
    });
    route
}
