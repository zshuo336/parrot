// SPDX-License-Identifier: AGPL-3.0-only
use parrot_remote::swim::{Member, MemberStatus, Membership, NodeAddrWire, Swim};
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use tokio::sync::{mpsc, watch, Mutex};

#[tokio::test(start_paused = true)]
async fn simultaneous_observers_spread_checks_and_complete_the_live_sweep() {
    let live = ["a", "b", "d", "f", "g"];
    let mut incoming = Vec::new();
    let mut tasks = Vec::new();
    let (shutdown, stopping) = watch::channel(false);
    for observer in live {
        let mut membership = Membership::new(0);
        for name in live.into_iter().chain(["c"]) {
            let status = if name == "c" {
                MemberStatus::Dead
            } else {
                MemberStatus::Alive
            };
            membership.members.insert(
                name.into(),
                Member {
                    node_id: name.into(),
                    addr: NodeAddrWire {
                        node_id: name.into(),
                        scheme: "mem".into(),
                        host: String::new(),
                        port: 0,
                    },
                    status,
                    incarnation: 1,
                    status_until_ms: u64::MAX,
                    metadata: Default::default(),
                },
            );
        }
        let swim = Arc::new(Swim {
            self_node: observer.into(),
            membership: Arc::new(Mutex::new(membership)),
            config: Default::default(),
        });
        let (probed, rx) = mpsc::unbounded_channel();
        incoming.push(rx);
        let (gossip, _unused) = mpsc::channel(1);
        tasks.push(tokio::spawn(swim.run(
            Box::new(move |target| {
                probed.send(target).unwrap();
                Box::pin(async { true })
            }),
            gossip,
            stopping.clone(),
        )));
    }
    let mut seen = vec![BTreeSet::new(); live.len()];
    for _ in 1..live.len() {
        let mut round = BTreeSet::new();
        for (i, rx) in incoming.iter_mut().enumerate() {
            let target = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_ne!(target, live[i]);
            assert!(
                seen[i].insert(target.clone()),
                "repeated target before a complete sweep"
            );
            round.insert(target);
        }
        assert_eq!(
            round,
            live.into_iter().map(str::to_owned).collect(),
            "concurrent probes must cover every live target"
        );
    }
    shutdown.send(true).unwrap();
    for task in tasks {
        task.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn queued_digest_retains_only_the_selected_recipient_list() {
    let mut membership = Membership::new(0);
    for index in 0..512 {
        let name = format!("peer-{index:03}");
        membership.members.insert(
            name.clone(),
            Member {
                node_id: name.clone(),
                addr: NodeAddrWire {
                    node_id: name,
                    scheme: "mem".into(),
                    host: String::new(),
                    port: 0,
                },
                status: if index == 1 {
                    MemberStatus::Dead
                } else {
                    MemberStatus::Alive
                },
                incarnation: 1,
                status_until_ms: u64::MAX,
                metadata: Default::default(),
            },
        );
    }
    let swim = Arc::new(Swim {
        self_node: "peer-000".into(),
        membership: Arc::new(Mutex::new(membership)),
        config: Default::default(),
    });
    let fanout = swim.config.gossip_fanout;
    let (out, mut incoming) = mpsc::channel(4);
    let (stop, stopping) = watch::channel(false);
    let task = tokio::spawn(swim.run(Box::new(|_| Box::pin(async { true })), out, stopping));
    for first in [1, 1 + fanout] {
        let (gossip, targets) = incoming.recv().await.unwrap();
        assert!(gossip.events.is_empty());
        let expected: Vec<_> = (first..first + fanout)
            .map(|i| format!("peer-{i:03}"))
            .collect();
        assert_eq!(targets, expected);
        println!(
            "members=512 fanout={fanout} queued_recipient_capacity={}",
            targets.capacity()
        );
        assert!(
            targets.capacity() <= 2 * fanout,
            "queued digest retains {} recipient slots for fanout {fanout}",
            targets.capacity()
        );
    }
    stop.send(true).unwrap();
    task.await.unwrap();
}
