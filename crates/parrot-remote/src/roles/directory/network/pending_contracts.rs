use super::*;
use crate::registry::pending_contracts::{pending, Peer};

fn heartbeat() -> RaftRpc {
    RaftRpc::AppendEntries {
        term: 2,
        leader: "leader".into(),
        prev_log_index: 1,
        prev_log_term: 2,
        entries: vec![],
        leader_commit: 1,
    }
}

#[tokio::test]
async fn heartbeat_and_read_probe_survive_the_same_disk_turn() {
    let (tx, mut rx) = peer_queue();
    let probe = RaftRpc::ReadIndex {
        term: 2,
        leader: "leader".into(),
        context: 42,
    };
    // Hold the receiver until the disk owner has emitted its entire heartbeat.
    for rpc in [heartbeat(), probe.clone()] {
        tx.enqueue("group", rpc).unwrap();
    }
    drop(tx);
    let mut delivered = Vec::new();
    while let Some(bytes) = rx.recv().await {
        delivered.push(decode(&bytes, "group", "leader").unwrap());
    }
    assert!(delivered.contains(&heartbeat()));
    assert!(
        delivered.contains(&probe),
        "heartbeat displaced a fresh read probe"
    );
}

#[tokio::test]
async fn saturated_read_responses_leave_room_for_replication() {
    let (tx, mut rx) = peer_queue();
    for context in 1..=128 {
        tx.enqueue("group", RaftRpc::ReadIndexResp { term: 2, context })
            .unwrap();
    }
    let ack = RaftRpc::AppendEntriesResp {
        term: 2,
        success: true,
        match_index: 1,
    };
    tx.enqueue("group", ack.clone()).unwrap();
    drop(tx);
    let mut delivered = Vec::new();
    while let Some(bytes) = rx.recv().await {
        delivered.push(decode(&bytes, "group", "follower").unwrap());
    }
    assert!(
        delivered.iter().take(2).any(|rpc| rpc == &ack),
        "read replies displaced replication"
    );
    assert_eq!(
        delivered.len(),
        65,
        "one replication slot and 64 read contexts"
    );
}

async fn pump_ownership(cancel: bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut peer = Peer::new().await;
        let stop = CancellationToken::new();
        let (tx, rx) = peer_queue();
        tx.replication
            .send(Bytes::from_static(b"raft-request"))
            .await
            .unwrap();
        let mut sending = Box::pin(pump(
            Arc::downgrade(&peer.remote),
            stop.clone(),
            vec![peer.address.clone()],
            rx,
            Duration::from_secs(3),
        ));
        pending(sending.as_mut());
        let cid = peer
            .request(
                &format!("parrot://{}{RAFT_PATH}", peer.address.node_id),
                RAFT_KEY,
            )
            .await;
        if cancel {
            assert!(peer.remote.callbacks.remove(cid));
        } else {
            peer.respond(cid, Bytes::new(), RAFT_ACK_KEY).await;
        }
        let replacement = peer.replacement(cid);
        if cancel {
            stop.cancel();
            sending.await;
        } else {
            pending(sending.as_mut());
            stop.cancel();
            sending.await;
        }
        peer.check_replacement(cid, replacement);
        peer.close().await;
    })
    .await
    .expect("Raft sender ownership made no progress");
}

#[tokio::test]
async fn raft_acceptance_preserves_reused_id() {
    pump_ownership(false).await;
}
#[tokio::test]
async fn raft_cancellation_preserves_reused_id() {
    pump_ownership(true).await;
}
