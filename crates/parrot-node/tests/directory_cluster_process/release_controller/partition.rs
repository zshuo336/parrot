// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::{
    admin_v2::{WiringFence, WiringPermit, WiringPhase},
    component_instance::ComponentWiring,
    system::ComponentPeer,
    RemoteError,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{oneshot, watch},
};

// Gate the observer's already authenticated connection. Keep the TLS stream and
// the RPC intact so the assertion sees the host's reply to the original call.
pub(super) struct Delay {
    pause: watch::Sender<bool>,
    buffered: oneshot::Receiver<()>,
}

impl Delay {
    pub(super) async fn connect(remote: &Arc<RemoteActorSystem>, host: &NodeAddr) -> Self {
        let (proxy, delay) = Self::listen(host).await;
        remote.connect(&proxy).await.unwrap();
        delay
    }
    pub(super) async fn listen(host: &NodeAddr) -> (NodeAddr, Self) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = NodeAddr::tcp(&host.node_id, listener.local_addr().unwrap());
        let addr = host.addr;
        let (pause, mut paused) = watch::channel(false);
        let (notice, buffered) = oneshot::channel();
        tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut server = TcpStream::connect(addr).await.unwrap();
            let (mut uplink, mut downstream) = client.split();
            let (mut downlink, mut upstream) = server.split();
            let upload = async {
                let mut buf = [0; 8192];
                let mut notify = Some(notice);
                loop {
                    let n = uplink.read(&mut buf).await?;
                    if n == 0 {
                        return Ok::<_, std::io::Error>(());
                    }
                    if *paused.borrow() {
                        if let Some(n) = notify.take() {
                            let _ = n.send(());
                        }
                        if paused.wait_for(|p| !*p).await.is_err() {
                            return Ok(());
                        }
                    }
                    upstream.write_all(&buf[..n]).await?;
                }
            };
            tokio::select! {
                _ = upload => {},
                _ = tokio::io::copy(&mut downlink, &mut downstream) => {},
            }
        });
        (proxy, Self { pause, buffered })
    }
    pub(super) fn pause(self) -> (watch::Sender<bool>, oneshot::Receiver<()>) {
        self.pause.send(true).unwrap();
        (self.pause, self.buffered)
    }
}

pub(super) struct Replay {
    peer: ComponentPeer,
    source: [ComponentWiring; 1],
    decision: [u8; 16],
    fence: WiringFence,
}

impl Replay {
    pub(super) async fn capture(
        peer: ComponentPeer,
        pending: &Value,
        revision: u64,
        decision: [u8; 16],
        held: bool,
    ) -> Self {
        let address = |i: usize, component: &str| ComponentAddress {
            node: WORKERS[i].into(),
            component: component.into(),
            generation: serde_json::from_value(pending["generations"][component].clone()).unwrap(),
            path: format!("/user/{component}"),
        };
        let alpha = address(0, "alpha");
        let beta = address(1, "beta");
        let (from, to) = if held { (beta, alpha) } else { (alpha, beta) };
        let source = [ComponentWiring {
            source: from,
            aliases: BTreeMap::from([("/user/entry".into(), to)]),
        }];
        let attempt = serde_json::from_value(pending["attempt"].clone()).unwrap();
        // The journal write follows acquisition. Only the installed epoch may
        // replay Publish. A successful replay also verifies the complete digest.
        for epoch in 1..=revision {
            let fence = WiringFence { attempt, epoch };
            let permit = peer.request_wiring_permit(fence).await.unwrap();
            match peer
                .activate_node_wiring_with_permit(
                    &source,
                    decision,
                    if held {
                        WiringPhase::Hold
                    } else {
                        WiringPhase::Publish
                    },
                    Some(permit),
                )
                .await
            {
                Ok(_) => {
                    return Self {
                        peer,
                        source,
                        decision,
                        fence,
                    }
                }
                Err(RemoteError::AdminRejected { detail, .. })
                    if detail == "stale release controller epoch" => {}
                other => panic!("original publication replay: {other:?}"),
            }
        }
        panic!("no installed epoch before journal revision {revision}");
    }

    async fn rejected(&self, phase: WiringPhase, permit: Option<WiringPermit>, expected: &str) {
        let result = self
            .peer
            .activate_node_wiring_with_permit(&self.source, self.decision, phase, permit)
            .await;
        assert!(
            matches!(&result, Err(RemoteError::AdminRejected { detail, .. }) if detail == expected),
            "{result:?}"
        );
    }

    pub(super) async fn queue(
        self,
        delay: Delay,
        before_hold: bool,
    ) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>) {
        let permit = self.peer.request_wiring_permit(self.fence).await.unwrap();
        delay.pause.send(true).unwrap();
        let task = tokio::spawn(async move {
            let expected = if before_hold {
                "release wiring permit expired or invalid"
            } else {
                "stale release controller epoch"
            };
            self.rejected(WiringPhase::Publish, Some(permit), expected)
                .await;
            self.rejected(WiringPhase::Hold, Some(permit), expected)
                .await;
            for phase in [WiringPhase::Hold, WiringPhase::Publish] {
                self.rejected(phase, None, "elected wiring requires a controller epoch")
                    .await;
            }
        });
        tokio::time::timeout(Duration::from_secs(3), delay.buffered)
            .await
            .unwrap()
            .unwrap();
        (delay.pause, task)
    }
}
