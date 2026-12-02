// SPDX-License-Identifier: AGPL-3.0-only
//! Rust TLS and Wire endpoints exercise the stock Erlang escript.
use bytes::{Bytes, BytesMut};
use futures::{SinkExt, StreamExt};
use parrot_remote::{
    admin::{decode_sys_event, SysEvent},
    admin_v2::{
        encode_admin_cmd_v2, AdminArtifactRef, AdminCommandV2, AdminInstancePolicy, AdminReplyV2,
        ComponentDeploy,
    },
    error::{decode_err_payload, ErrCode},
    frame::{frame_type, Frame},
    handshake::{HandshakeAckBody, HandshakeBody, TopologyRole},
    tls::{self, TlsConfig},
    transport::FrameCodec,
};
use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::Stdio,
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    process::{Child, Command},
};
use tokio_rustls::{client, server};
use tokio_util::codec::Framed;

#[path = "ordered_sessions/pki.rs"]
mod pki;
use pki::Pki;

const GATEWAY: &str = "erlang.test";
const ACTOR: &str = "parrot://erlang.test/user/probe";
type Error = Box<dyn std::error::Error>;
type Client = Framed<client::TlsStream<TcpStream>, FrameCodec>;
type Server = Framed<server::TlsStream<TcpStream>, FrameCodec>;

async fn gateway(dir: &Path, creds: &TlsConfig, hub: Option<&TcpListener>) -> (Child, u16) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../interop/erlang/parrot_gw.es");
    let mut command = Command::new("escript");
    command
        .arg(path)
        .args(["0", "listen=127.0.0.1"])
        .kill_on_drop(true)
        .stdout(std::fs::File::create(dir.join("gateway.log")).unwrap())
        .stderr(Stdio::inherit());
    for (key, _) in std::env::vars_os().filter(|(k, _)| k.to_string_lossy().starts_with("PARROT_"))
    {
        command.env_remove(key);
    }
    for (var, bytes) in [
        ("PARROT_TLS_CA", &creds.ca_pem),
        ("PARROT_TLS_CERT", &creds.cert_pem),
        ("PARROT_TLS_KEY", &creds.key_pem),
    ] {
        let file = dir.join(var);
        std::fs::write(&file, bytes).unwrap();
        command.env(var, file);
    }
    command
        .env("PARROT_NODE_ID", GATEWAY)
        .env("PARROT_SECURITY_MODE", "mtls")
        .env("PARROT_ADMIN_NODES", "operator.test")
        .env(
            "PARROT_ERL_ACTOR_ACL",
            r#"{"/user/probe":["reader.test","hub.test"],"/user/state":["reader.test"]}"#,
        );
    if let Some(hub) = hub {
        command
            .env("PARROT_TLS_PEER", "hub.test")
            .arg(format!("parrot={}", hub.local_addr().unwrap()));
    }
    let mut child = command.spawn().unwrap();
    let port = loop {
        let mut line = String::new();
        BufReader::new(std::fs::File::open(dir.join("gateway.log")).unwrap())
            .read_line(&mut line)
            .unwrap();
        if let Some(port) = line
            .strip_prefix("PARROT_ERL_PORT=")
            .and_then(|p| p.strip_suffix('\n'))
        {
            break port.trim().parse().unwrap();
        }
        assert!(
            child.try_wait().unwrap().is_none(),
            "gateway exited before readiness: {line}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    (child, port)
}

fn hello(name: &str, role: TopologyRole) -> Bytes {
    let mut body = BytesMut::new();
    HandshakeBody {
        node_id: name.into(),
        topology_role: role,
        ..Default::default()
    }
    .encode_tlv(&mut body)
    .unwrap();
    body.freeze()
}

async fn connect(
    port: u16,
    creds: &TlsConfig,
    name: &str,
    role: TopologyRole,
) -> Result<Client, Error> {
    let tcp = TcpStream::connect(("127.0.0.1", port)).await?;
    let tls = tls::client_connector(creds)?
        .connect(GATEWAY.try_into()?, tcp)
        .await?;
    tls::verify_node_identity(tls.get_ref().1.peer_certificates().unwrap(), GATEWAY)?;
    let mut io = Framed::new(tls, FrameCodec);
    io.send(Frame::handshake(hello(name, role))).await?;
    let ack = io.next().await.ok_or("closed before ACK")??;
    assert_eq!(ack.header.frame_type, frame_type::HANDSHAKE_ACK);
    assert_eq!(HandshakeAckBody::decode_tlv(&ack.payload)?.node_id, GATEWAY);
    Ok(io)
}

async fn accept(listener: &TcpListener, creds: &TlsConfig) -> Result<Server, Error> {
    let (tcp, _) = listener.accept().await?;
    let stream = tls::server_acceptor(creds)?.accept(tcp).await?;
    tls::verify_node_identity(stream.get_ref().1.peer_certificates().unwrap(), GATEWAY)?;
    let mut peer = Framed::new(stream, FrameCodec);
    let request = peer.next().await.ok_or("closed before HELLO")??;
    assert_eq!(request.header.frame_type, frame_type::HANDSHAKE);
    assert_eq!(
        HandshakeBody::decode_tlv(&request.payload)?.node_id,
        GATEWAY
    );
    Ok(peer)
}

fn ping(cid: u64) -> Frame {
    Frame::ask(
        cid,
        ACTOR,
        "bin:u:Ping",
        Bytes::copy_from_slice(&39u64.to_le_bytes()),
        None,
    )
}
fn pong(reply: Frame, cid: u64) {
    assert_eq!(
        (reply.header.frame_type, reply.header.correlation_id),
        (frame_type::REPLY, cid)
    );
    assert_eq!(reply.type_key, "bin:u:Pong");
    assert_eq!(reply.payload.as_ref(), 42u64.to_le_bytes());
}
fn forbidden(reply: Frame, cid: u64) {
    assert_eq!(
        (reply.header.frame_type, reply.header.correlation_id),
        (frame_type::REPLY_ERR, cid)
    );
    assert_eq!(
        decode_err_payload(&reply.payload).unwrap().0,
        ErrCode::Forbidden
    );
}

async fn check_tell_effects(dir: &Path, reader: &mut Client, operator: &mut Client) {
    let artifact = dir.join("artifact");
    std::fs::create_dir(&artifact).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../interop/erlang/test_beam_host_fixture.erl");
    assert!(Command::new("erlc")
        .arg("-o")
        .arg(&artifact)
        .arg(fixture)
        .kill_on_drop(true)
        .status()
        .await
        .unwrap()
        .success());
    let control = dir.to_str().unwrap().as_bytes();
    let mut config = (control.len() as u32).to_be_bytes().to_vec();
    config.extend_from_slice(control);
    let deploy = AdminCommandV2::DeployComponent {
        req_id: 50,
        component: ComponentDeploy {
            name: "state".into(),
            version: "1".into(),
            instances: AdminInstancePolicy::Singleton,
            artifact: AdminArtifactRef::Beam {
                app: "test_beam_host_fixture".into(),
                uri: Some(format!("file://{}", artifact.display())),
            },
            config: Some(config),
        },
    };
    let deployed = admin(operator, deploy).await;
    assert!(
        matches!(deployed, AdminReplyV2::Deployed { .. }),
        "{deployed:?}"
    );
    let path = "/user/state";
    reader
        .send(Frame::tell_with_ack(51, path, "inc", Bytes::new()))
        .await
        .unwrap();
    let receipt = reader.next().await.unwrap().unwrap();
    assert_eq!(
        (
            receipt.header.frame_type,
            receipt.header.correlation_id,
            receipt.type_key.as_str()
        ),
        (frame_type::REPLY, 51, "parrot:completion#v1")
    );
    operator
        .send(Frame::tell(path, "inc", Bytes::new()))
        .await
        .unwrap();
    operator
        .send(Frame::tell_with_ack(52, path, "inc", Bytes::new()))
        .await
        .unwrap();
    forbidden(operator.next().await.unwrap().unwrap(), 52);
    reader
        .send(Frame::ask(53, path, "count", Bytes::new(), None))
        .await
        .unwrap();
    let count = reader.next().await.unwrap().unwrap();
    assert_eq!(
        (
            count.header.frame_type,
            count.header.correlation_id,
            count.type_key.as_str()
        ),
        (frame_type::REPLY, 53, "count")
    );
    assert_eq!(count.payload.as_ref(), 1u64.to_le_bytes());
    let stopped = admin(
        operator,
        AdminCommandV2::StopComponent {
            req_id: 54,
            path_prefix: path.into(),
        },
    )
    .await;
    assert!(matches!(stopped, AdminReplyV2::Stopped { .. }));
}
async fn admin(io: &mut Client, command: AdminCommandV2) -> AdminReplyV2 {
    let cid = command.req_id();
    let mut f = Frame::handshake(encode_admin_cmd_v2(&command));
    f.header.frame_type = frame_type::SYSTEM_EVENT;
    f.header.correlation_id = cid;
    f.path = "/_admin".into();
    io.send(f).await.unwrap();
    let reply = io.next().await.unwrap().unwrap();
    assert_eq!(
        (reply.header.frame_type, reply.header.correlation_id),
        (frame_type::SYSTEM_EVENT, cid)
    );
    let SysEvent::AdminReplyV2(out) = decode_sys_event(&reply.payload).unwrap() else {
        panic!("expected admin-v2")
    };
    assert_eq!(out.req_id(), cid);
    out
}

#[tokio::test]
#[ignore = "requires Erlang OTP 27+; run make test-erl-mtls"]
async fn listener_authenticates_and_applies_separate_permissions() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let pki = Pki::new().with_hub("hub.test");
        let (mut gateway, port) = gateway(dir.path(), &pki.node(GATEWAY), None).await;
        let normal = TopologyRole::Normal;
        let mut reader = connect(port, &pki.node("reader.test"), "reader.test", normal)
            .await
            .unwrap();
        let mut operator = connect(port, &pki.node("operator.test"), "operator.test", normal)
            .await
            .unwrap();
        reader.send(ping(31)).await.unwrap();
        pong(reader.next().await.unwrap().unwrap(), 31);
        operator.send(ping(32)).await.unwrap();
        forbidden(operator.next().await.unwrap().unwrap(), 32);
        let mut forwarded = ping(33);
        forwarded.header.hop_count = 1;
        reader.send(forwarded).await.unwrap();
        forbidden(reader.next().await.unwrap().unwrap(), 33);
        let mut elsewhere = ping(34);
        elsewhere.path = "parrot://elsewhere/user/probe".into();
        reader.send(elsewhere).await.unwrap();
        forbidden(reader.next().await.unwrap().unwrap(), 34);
        let request = || AdminCommandV2::MetricsReport { req_id: 42 };
        assert!(matches!(
            admin(&mut reader, request()).await,
            AdminReplyV2::Failed { code: 13, .. }
        ));
        assert!(matches!(
            admin(&mut operator, request()).await,
            AdminReplyV2::Metrics { .. }
        ));
        let tell = || Frame::tell_with_ack(39, ACTOR, "bin:u:Ping", Bytes::from_static(&[0; 8]));
        reader.send(tell()).await.unwrap();
        let receipt = reader.next().await.unwrap().unwrap();
        assert_eq!(
            (
                receipt.header.frame_type,
                receipt.header.correlation_id,
                receipt.type_key.as_str()
            ),
            (frame_type::REPLY, 39, "parrot:completion#v1")
        );
        operator.send(tell()).await.unwrap();
        forbidden(operator.next().await.unwrap().unwrap(), 39);
        check_tell_effects(dir.path(), &mut reader, &mut operator).await;
        let hub = pki.node("hub.test");
        assert!(connect(port, &hub, "hub.test", TopologyRole::Hub)
            .await
            .is_ok());
        let mut foreign = Pki::new().node("reader.test");
        foreign.ca_pem = hub.ca_pem.clone();
        for (cert, claim, role) in [
            (pki.node("reader.test"), "operator.test", normal),
            (pki.node("reader.test"), "reader.test", TopologyRole::Hub),
            (hub, "hub.test", TopologyRole::Border),
            (foreign, "reader.test", normal),
        ] {
            assert!(tokio::time::timeout(
                Duration::from_secs(3),
                connect(port, &cert, claim, role)
            )
            .await
            .unwrap()
            .is_err());
        }
        reader.send(ping(40)).await.unwrap();
        pong(reader.next().await.unwrap().unwrap(), 40);
        gateway.kill().await.unwrap();
    })
    .await
    .expect("Erlang listener contract exceeded deadline");
}

#[tokio::test]
#[ignore = "requires Erlang OTP 27+; run make test-erl-mtls"]
async fn registration_and_hinted_link_authenticate_their_own_peer() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let pki = Pki::new().with_hub("hub.test");
        let hub = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let target = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, port) = gateway(dir.path(), &pki.node(GATEWAY), Some(&hub)).await;
        let mut registration = accept(&hub, &pki.node("hub.test")).await.unwrap();
        registration
            .send(Frame::handshake_ack(hello("hub.test", TopologyRole::Hub)))
            .await
            .unwrap();
        registration.send(ping(41)).await.unwrap();
        pong(registration.next().await.unwrap().unwrap(), 41);
        let mut incoming = connect(
            port,
            &pki.node("reader.test"),
            "reader.test",
            TopologyRole::Normal,
        )
        .await
        .unwrap();
        incoming.send(ping(44)).await.unwrap();
        pong(incoming.next().await.unwrap().unwrap(), 44);
        let hint = Frame::try_route_hint("reader.test", &target.local_addr().unwrap().to_string())
            .unwrap();
        registration.send(hint).await.unwrap();
        // Both the SAN and the unique subject CN must identify the named direct peer.
        for (cn, san) in [("reader.test", "other.test"), ("other.test", "reader.test")] {
            assert!(accept(&target, &pki.node_with_san(cn, san, None))
                .await
                .is_err());
            registration.send(Frame::heartbeat()).await.unwrap();
            assert_eq!(
                registration
                    .next()
                    .await
                    .unwrap()
                    .unwrap()
                    .header
                    .frame_type,
                frame_type::HEARTBEAT_ACK
            );
        }
        let mut wrong_ack = accept(&target, &pki.node("reader.test")).await.unwrap();
        wrong_ack
            .send(Frame::handshake_ack(hello(
                "hub.test",
                TopologyRole::Normal,
            )))
            .await
            .unwrap();
        assert!(!matches!(wrong_ack.next().await, Some(Ok(_))));
        registration.send(Frame::heartbeat()).await.unwrap();
        assert_eq!(
            registration
                .next()
                .await
                .unwrap()
                .unwrap()
                .header
                .frame_type,
            frame_type::HEARTBEAT_ACK
        );
        let mut direct = accept(&target, &pki.node("reader.test")).await.unwrap();
        direct
            .send(Frame::handshake_ack(hello(
                "reader.test",
                TopologyRole::Normal,
            )))
            .await
            .unwrap();
        direct.send(ping(42)).await.unwrap();
        pong(direct.next().await.unwrap().unwrap(), 42);
        // A normal authenticated reader cannot initiate another direct connection.
        let unused = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        direct
            .send(
                Frame::try_route_hint("other.test", &unused.local_addr().unwrap().to_string())
                    .unwrap(),
            )
            .await
            .unwrap();
        direct.send(Frame::heartbeat()).await.unwrap();
        assert_eq!(
            direct.next().await.unwrap().unwrap().header.frame_type,
            frame_type::HEARTBEAT_ACK
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(300), unused.accept())
                .await
                .is_err()
        );
        registration.send(ping(43)).await.unwrap();
        pong(registration.next().await.unwrap().unwrap(), 43);
        gateway.kill().await.unwrap();
    })
    .await
    .expect("Erlang registration contract exceeded deadline");
}
