// SPDX-License-Identifier: AGPL-3.0-only
//! Rust TLS and Wire peers against the stock Python gateway and a real Ray worker.
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use parrot_remote::{
    admin_v2::{
        AdminArtifactRef, AdminCommandV2, AdminInstancePolicy, AdminReplyV2, ComponentDeploy,
    },
    frame::{frame_type, Frame},
    handshake::TopologyRole,
    tls::TlsConfig,
};
use std::{collections::BTreeSet, path::Path, time::Duration};
use tokio::{
    net::TcpListener,
    process::{Child, Command},
};

#[path = "gateway_mtls/deployed_full_frames.rs"]
mod deployed_full_frames;
mod gateway_mtls;
#[path = "ordered_sessions/pki.rs"]
mod pki;
#[path = "gateway_mtls/ray_completion.rs"]
mod ray_completion;
use gateway_mtls::{accept, admin, connect, forbidden, hello};
use pki::Pki;

const NODE: &str = "ray.test";
const ACTOR: &str = "parrot://ray.test/user/probe";
const NORMAL: TopologyRole = TopologyRole::Normal;

fn gateway(dir: &Path, creds: &TlsConfig, upstream: Option<&TcpListener>) -> Child {
    let mut command = Command::new("python3");
    command
        .args(["-u", "-m", "parrot_protocol.ray_gw", "0"])
        .kill_on_drop(true)
        .stdout(std::fs::File::create(dir.join("gateway.log")).unwrap())
        .stderr(std::fs::File::create(dir.join("gateway.err")).unwrap());
    for (name, _) in std::env::vars_os().filter(|(k, _)| k.to_string_lossy().starts_with("PARROT_"))
    {
        command.env_remove(name);
    }
    for (name, pem) in [
        ("PARROT_TLS_CA", &creds.ca_pem),
        ("PARROT_TLS_CERT", &creds.cert_pem),
        ("PARROT_TLS_KEY", &creds.key_pem),
    ] {
        let path = dir.join(name);
        std::fs::write(&path, pem).unwrap();
        command.env(name, path);
    }
    if let Some(listener) = upstream {
        command
            .env("PARROT_TLS_PEER", "hub.test")
            .arg(format!("parrot={}", listener.local_addr().unwrap()));
    }
    command
        .env(
            "PYTHONPATH",
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../interop/python"),
        )
        .env("PARROT_NODE_ID", NODE)
        .env("PARROT_SECURITY_MODE", "mtls")
        .env("PARROT_ADMIN_NODES", "operator.test")
        .env(
            "PARROT_RAY_ACTOR_ACL",
            r#"{"/user/probe":["reader.test","hub.test"],"/user/state":["reader.test"]}"#,
        )
        .spawn()
        .unwrap()
}

async fn stop(mut child: Child) {
    assert!(Command::new("kill")
        .arg("-TERM")
        .arg(child.id().unwrap().to_string())
        .status()
        .await
        .unwrap()
        .success());
    assert!(tokio::time::timeout(Duration::from_secs(30), child.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
}

#[path = "gateway_mtls/crl_fixture.rs"]
mod crl_fixture;
use crl_fixture::crl;

async fn reload(dir: &Path, child: &mut Child, success: bool) {
    let path = dir.join("gateway.err");
    let offset = std::fs::metadata(&path).unwrap().len() as usize;
    assert!(Command::new("kill")
        .arg("-HUP")
        .arg(child.id().unwrap().to_string())
        .status()
        .await
        .unwrap()
        .success());
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let bytes = std::fs::read(&path).unwrap();
            let tail = String::from_utf8_lossy(&bytes[offset..]);
            if let Some(line) = tail.lines().find(|l| l.starts_with("[ray-gw] mTLS ")) {
                eprintln!("{line}");
                assert_eq!(line.contains("credentials reloaded"), success, "{line}");
                break;
            }
            assert!(
                child.try_wait().unwrap().is_none(),
                "Ray exited while reloading: {tail}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("Ray did not acknowledge credential reload");
}

fn ping(cid: u64) -> Frame {
    Frame::ask(
        cid,
        ACTOR,
        "bin:u:Ping",
        Bytes::copy_from_slice(&40u64.to_le_bytes()),
        None,
    )
}

fn pong(reply: Frame) -> u64 {
    assert_eq!(reply.header.frame_type, frame_type::REPLY);
    assert_eq!(reply.type_key, "bin:u:Pong");
    assert_eq!(reply.payload.as_ref(), 42u64.to_le_bytes());
    reply.header.correlation_id
}

#[tokio::test]
#[ignore = "requires real Ray; run make test-ray-mtls"]
async fn listener_enforces_identity_actor_and_admin_permissions() {
    let seconds: u64 = std::env::var("PARROT_RAY_FULL_SECONDS")
        .unwrap_or_else(|_| "0".into())
        .parse()
        .unwrap();
    assert!(seconds <= 3600);
    tokio::time::timeout(Duration::from_secs(120 + seconds), async {
        let dir = tempfile::tempdir().unwrap();
        let pki = Pki::new().with_hub("hub.test");
        let mut child = gateway(dir.path(), &pki.node(NODE), None);
        let port = loop {
            let log = std::fs::read_to_string(dir.path().join("gateway.log")).unwrap();
            if let Some(port) = log
                .lines()
                .find_map(|line| line.strip_prefix("RAY_GW_PORT="))
            {
                break port.parse().unwrap();
            }
            assert!(
                child.try_wait().unwrap().is_none(),
                "gateway exited before listen"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let reader_cert = pki.issue("reader.test", "reader.test", None, Some(13));
        let mut reader = connect(NODE, port, &reader_cert, "reader.test", NORMAL)
            .await
            .unwrap();
        let mut operator = connect(
            NODE,
            port,
            &pki.node("operator.test"),
            "operator.test",
            NORMAL,
        )
        .await
        .unwrap();
        // Exercise concurrent TLS reads and outbox writes. ASK replies may complete out of order.
        for cid in 100..148 {
            reader.send(ping(cid)).await.unwrap();
        }
        let mut ids = BTreeSet::new();
        for _ in 100..148 {
            assert!(ids.insert(pong(reader.next().await.unwrap().unwrap())));
        }
        assert_eq!(ids, (100..148).collect());
        operator.send(ping(1)).await.unwrap();
        forbidden(operator.next().await.unwrap().unwrap(), 1);
        let mut wrong = ping(2);
        wrong.path = "parrot://other.test/user/probe".into();
        reader.send(wrong).await.unwrap();
        forbidden(reader.next().await.unwrap().unwrap(), 2);
        let mut forwarded = ping(3);
        forwarded.header.hop_count = 1;
        reader.send(forwarded).await.unwrap();
        forbidden(reader.next().await.unwrap().unwrap(), 3);
        assert!(matches!(
            admin(&mut reader, AdminCommandV2::MetricsReport { req_id: 4 }).await,
            AdminReplyV2::Failed { code: 13, .. }
        ));
        let artifact = dir.path().join("artifact");
        std::fs::create_dir(&artifact).unwrap();
        std::fs::write(
            artifact.join("counter.py"),
            r#"from parrot_protocol.ray_gw import ParrotDispatcher
from pathlib import Path
import json
import os
import time

def parrot_entry(ctx):
    dispatch = ParrotDispatcher()
    count = 0
    full_rounds = [0] * 8
    @dispatch.handler('full')
    def full(key, payload):
        lane = payload[4]
        if full_rounds[lane] != int.from_bytes(payload[:4], 'little'):
            raise ValueError('unexpected full-frame round')
        full_rounds[lane] += 1
        return 'full', payload
    @dispatch.handler('full-stats')
    def full_stats(key, payload):
        return 'full-stats', json.dumps([os.getpid(), full_rounds]).encode()
    @dispatch.handler('inc')
    def increment(key, payload):
        nonlocal count
        count += 1
        return 'count', count.to_bytes(8, 'little')
    @dispatch.handler('count')
    def read(key, payload):
        return 'count', count.to_bytes(8, 'little')
    @dispatch.handler('bin:ray_contract::Add#v1')
    def add(key, payload):
        nonlocal count
        value, = payload
        if value == 0:
            raise ValueError('zero rejected')
        if value == 11:
            root = Path(__GATE_DIR__)
            (root / 'entered').touch()
            deadline = time.monotonic() + 15
            while not (root / 'release').exists():
                if time.monotonic() >= deadline:
                    raise TimeoutError('test gate not released')
                time.sleep(.01)
        count += value
        return 'count', count.to_bytes(8, 'little')
    return dispatch
"#
            .replace("__GATE_DIR__", &serde_json::to_string(dir.path()).unwrap()),
        )
        .unwrap();
        let deployed = admin(
            &mut operator,
            AdminCommandV2::DeployComponent {
                req_id: 5,
                component: ComponentDeploy {
                    name: "state".into(),
                    version: "1".into(),
                    instances: AdminInstancePolicy::Singleton,
                    config: None,
                    artifact: AdminArtifactRef::PyModule {
                        module: "counter".into(),
                        runtime_env: None,
                        uri: Some(format!("file://{}", artifact.display())),
                    },
                },
            },
        )
        .await;
        assert!(
            matches!(deployed, AdminReplyV2::Deployed { .. }),
            "{deployed:?}"
        );
        operator
            .send(Frame::tell("/user/state", "inc", Bytes::new()))
            .await
            .unwrap();
        operator.send(Frame::heartbeat()).await.unwrap();
        assert_eq!(
            operator.next().await.unwrap().unwrap().header.frame_type,
            frame_type::HEARTBEAT_ACK
        );
        reader
            .send(Frame::tell("/ray/user/state", "inc", Bytes::new()))
            .await
            .unwrap();
        reader
            .send(Frame::ask(6, "/user/state", "count", Bytes::new(), None))
            .await
            .unwrap();
        let count = reader.next().await.unwrap().unwrap();
        assert_eq!(
            (
                count.header.frame_type,
                count.header.correlation_id,
                count.type_key.as_str()
            ),
            (frame_type::REPLY, 6, "count")
        );
        assert_eq!(count.payload.as_ref(), 1u64.to_le_bytes());
        ray_completion::exercise(port, &reader_cert, dir.path()).await;
        reader
            .send(Frame::ask(17, "/user/state", "count", Bytes::new(), None))
            .await
            .unwrap();
        let count = reader.next().await.unwrap().unwrap();
        assert_eq!(
            (count.header.frame_type, count.header.correlation_id),
            (frame_type::REPLY, 17)
        );
        assert_eq!(count.payload.as_ref(), 22u64.to_le_bytes());
        eprintln!("RAY-COMPLETION PASS total=22 callbacks=0");
        deployed_full_frames::exercise("RAY", &mut reader, child.id().unwrap(), seconds).await;
        let next_server = pki.node(NODE);
        std::fs::write(dir.path().join("PARROT_TLS_KEY"), &next_server.key_pem).unwrap();
        reload(dir.path(), &mut child, false).await;
        reader.send(ping(10)).await.unwrap();
        assert_eq!(pong(reader.next().await.unwrap().unwrap()), 10);
        std::fs::write(dir.path().join("PARROT_TLS_CERT"), &next_server.cert_pem).unwrap();
        let ca_path = dir.path().join("PARROT_TLS_CA");
        std::fs::write(
            &ca_path,
            [reader_cert.ca_pem.as_slice(), &crl(&pki, 2, &[13])].concat(),
        )
        .unwrap();
        reload(dir.path(), &mut child, true).await;
        assert!(!matches!(reader.next().await, Some(Ok(_))));
        assert!(!matches!(operator.next().await, Some(Ok(_))));
        assert!(connect(NODE, port, &reader_cert, "reader.test", NORMAL)
            .await
            .is_err());
        let reader_cert = pki.issue("reader.test", "reader.test", None, Some(14));
        reader = connect(NODE, port, &reader_cert, "reader.test", NORMAL)
            .await
            .unwrap();
        let presented = reader.get_ref().get_ref().1.peer_certificates().unwrap();
        use tokio_rustls::rustls::pki_types::{pem::PemObject, CertificateDer};
        assert_eq!(
            presented[0],
            CertificateDer::from_pem_slice(&next_server.cert_pem).unwrap()
        );
        reader
            .send(Frame::ask(11, "/user/state", "count", Bytes::new(), None))
            .await
            .unwrap();
        let preserved = reader.next().await.unwrap().unwrap();
        assert_eq!(
            (preserved.header.frame_type, preserved.header.correlation_id),
            (frame_type::REPLY, 11)
        );
        assert_eq!(preserved.payload.as_ref(), 22u64.to_le_bytes());
        for bad in [
            reader_cert.ca_pem.clone(),
            [reader_cert.ca_pem.as_slice(), &crl(&pki, 1, &[])].concat(),
            [reader_cert.ca_pem.as_slice(), &crl(&pki, 2, &[])].concat(),
        ] {
            std::fs::write(&ca_path, bad).unwrap();
            reload(dir.path(), &mut child, false).await;
            reader.send(ping(12)).await.unwrap();
            assert_eq!(pong(reader.next().await.unwrap().unwrap()), 12);
        }
        operator = connect(
            NODE,
            port,
            &pki.node("operator.test"),
            "operator.test",
            NORMAL,
        )
        .await
        .unwrap();
        assert!(matches!(
            admin(
                &mut operator,
                AdminCommandV2::StopComponent {
                    req_id: 7,
                    path_prefix: "/user/state".into()
                }
            )
            .await,
            AdminReplyV2::Stopped { .. }
        ));
        for (name, role) in [
            ("operator.test", NORMAL),
            ("reader.test", TopologyRole::Hub),
        ] {
            assert!(connect(NODE, port, &reader_cert, name, role).await.is_err());
        }
        let mut untrusted = Pki::new().node("reader.test");
        untrusted.ca_pem = reader_cert.ca_pem.clone();
        assert!(connect(NODE, port, &untrusted, "reader.test", NORMAL)
            .await
            .is_err());
        drop((reader, operator));
        stop(child).await;
    })
    .await
    .expect("Ray listener exceeded deadline")
}

#[tokio::test]
#[ignore = "requires real Ray; run make test-ray-mtls"]
async fn registration_and_hints_bind_each_dial_to_its_peer() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let dir = tempfile::tempdir().unwrap();
        let pki = Pki::new().with_hub("hub.test");
        let hub = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let target = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let mut child = gateway(dir.path(), &pki.node(NODE), Some(&hub));
        let hub_cert = pki.issue("hub.test", "hub.test", Some("parrot-role:hub"), Some(13));
        assert!(accept(
            NODE,
            &hub,
            &pki.node_with_san("hub.test", "wrong.test", None)
        )
        .await
        .is_err());
        let hint = Frame::try_route_hint("reader.test", &target.local_addr().unwrap().to_string())
            .unwrap();
        let mut upstream = accept(NODE, &hub, &hub_cert).await.unwrap();
        upstream
            .send(Frame::handshake_ack(hello("hub.test", NORMAL)))
            .await
            .unwrap();
        upstream.send(hint.clone()).await.unwrap();
        upstream.send(ping(8)).await.unwrap();
        assert_eq!(pong(upstream.next().await.unwrap().unwrap()), 8);
        assert!(
            tokio::time::timeout(Duration::from_millis(250), target.accept())
                .await
                .is_err()
        );
        drop(upstream);
        let mut hub_link = accept(NODE, &hub, &hub_cert).await.unwrap();
        hub_link
            .send(Frame::handshake_ack(hello("hub.test", TopologyRole::Hub)))
            .await
            .unwrap();
        for (cn, san) in [("reader.test", "wrong.test"), ("wrong.test", "reader.test")] {
            hub_link.send(hint.clone()).await.unwrap();
            assert!(accept(NODE, &target, &pki.node_with_san(cn, san, None))
                .await
                .is_err());
            // Each Ray hint owns one dial attempt. Wait for its link to retire.
            hub_link.send(Frame::heartbeat()).await.unwrap();
            assert_eq!(
                hub_link.next().await.unwrap().unwrap().header.frame_type,
                frame_type::HEARTBEAT_ACK
            );
        }
        hub_link.send(hint.clone()).await.unwrap();
        let mut wrong = accept(NODE, &target, &pki.node("reader.test"))
            .await
            .unwrap();
        wrong
            .send(Frame::handshake_ack(hello("wrong.test", NORMAL)))
            .await
            .unwrap();
        assert!(!matches!(wrong.next().await, Some(Ok(_))));
        hub_link.send(hint.clone()).await.unwrap();
        let old_target = pki.issue("reader.test", "reader.test", None, Some(14));
        let mut direct = accept(NODE, &target, &old_target).await.unwrap();
        direct
            .send(Frame::handshake_ack(hello("reader.test", NORMAL)))
            .await
            .unwrap();
        direct.send(ping(9)).await.unwrap();
        assert_eq!(pong(direct.next().await.unwrap().unwrap()), 9);
        std::fs::write(
            dir.path().join("PARROT_TLS_CA"),
            [hub_cert.ca_pem.as_slice(), &crl(&pki, 1, &[13, 14])].concat(),
        )
        .unwrap();
        reload(dir.path(), &mut child, true).await;
        assert!(!matches!(direct.next().await, Some(Ok(_))));
        assert!(!matches!(hub_link.next().await, Some(Ok(_))));
        assert!(accept(NODE, &hub, &hub_cert).await.is_err());
        let mut new_hub = accept(NODE, &hub, &pki.node("hub.test")).await.unwrap();
        new_hub
            .send(Frame::handshake_ack(hello("hub.test", TopologyRole::Hub)))
            .await
            .unwrap();
        new_hub.send(hint.clone()).await.unwrap();
        assert!(accept(NODE, &target, &old_target).await.is_err());
        new_hub.send(ping(15)).await.unwrap();
        assert_eq!(pong(new_hub.next().await.unwrap().unwrap()), 15);
        new_hub.send(hint).await.unwrap();
        let mut new_direct = accept(NODE, &target, &pki.node("reader.test"))
            .await
            .unwrap();
        new_direct
            .send(Frame::handshake_ack(hello("reader.test", NORMAL)))
            .await
            .unwrap();
        new_direct.send(ping(16)).await.unwrap();
        assert_eq!(pong(new_direct.next().await.unwrap().unwrap()), 16);
        drop((new_hub, new_direct));
        drop((direct, hub_link));
        stop(child).await;
    })
    .await
    .expect("Ray registration exceeded deadline")
}
