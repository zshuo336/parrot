// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::error::{decode_err_payload, ErrCode};
use parrot_remote::handshake::TopologyRole;
use parrot_remote::tls::{client_connector, server_acceptor, verify_node_identity, TlsConfig};
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;

struct Pki {
    directory: tempfile::TempDir,
    ca: Vec<u8>,
    issuer: Issuer<'static, KeyPair>,
}

impl Pki {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let key = KeyPair::generate().unwrap();
        let ca = params.self_signed(&key).unwrap().pem().into_bytes();
        let issuer = Issuer::new(params, key);
        Self {
            directory,
            ca,
            issuer,
        }
    }

    fn issue(&self, name: &str, dns: &str, role: Option<&str>) -> TlsConfig {
        let mut params = CertificateParams::new(vec![dns.to_owned()]).unwrap();
        params.distinguished_name.push(DnType::CommonName, name);
        if let Some(role) = role {
            params.distinguished_name.push(
                DnType::OrganizationalUnitName,
                format!("parrot-role:{role}"),
            );
        }
        let key = KeyPair::generate().unwrap();
        TlsConfig {
            cert_pem: params
                .signed_by(&key, &self.issuer)
                .unwrap()
                .pem()
                .into_bytes(),
            key_pem: key.serialize_pem().into_bytes(),
            ca_pem: self.ca.clone(),
        }
    }

    fn gateway(&self) -> Command {
        let creds = self.issue("jvm-gw-1", "jvm-gw-1", None);
        let mut cmd = gateway_command().unwrap();
        for (env, file, bytes) in [
            ("PARROT_TLS_CA", "ca.pem", creds.ca_pem),
            ("PARROT_TLS_CERT", "cert.pem", creds.cert_pem),
            ("PARROT_TLS_KEY", "key.pem", creds.key_pem),
        ] {
            let path = self.directory.path().join(file);
            std::fs::write(&path, bytes).unwrap();
            cmd.env(env, path);
        }
        cmd.env("PARROT_SECURITY_MODE", "mtls")
            .env(
                "PARROT_JVM_ACTOR_ACL",
                r#"{"/user/echo":["reader.test","hub.test"],"/user/state":["reader.test"]}"#,
            )
            .env("PARROT_ADMIN_NODES", "operator.test");
        cmd
    }
}

async fn session(
    port: u16,
    credentials: &TlsConfig,
    name: &str,
    role: TopologyRole,
) -> R<RawClient<impl AsyncRead + AsyncWrite + Unpin>> {
    let tcp = TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| e.to_string())?;
    let stream = client_connector(credentials)
        .unwrap()
        .connect("jvm-gw-1".try_into().unwrap(), tcp)
        .await
        .map_err(|e| e.to_string())?;
    verify_node_identity(stream.get_ref().1.peer_certificates().unwrap(), "jvm-gw-1").unwrap();
    RawClient::handshake(
        stream,
        HandshakeBody {
            node_id: name.into(),
            topology_role: role,
            ..Default::default()
        },
    )
    .await
}

fn assert_denied(frame: Frame) {
    assert_eq!(frame.header.frame_type, frame_type::REPLY_ERR);
    assert_eq!(
        decode_err_payload(&frame.payload).unwrap().0,
        ErrCode::Forbidden
    );
}

#[tokio::test]
#[ignore = "requires Java 21 and a built gateway; run make test-jvm-gateway"]
async fn authenticated_listener_enforces_actor_admin_and_role() {
    let pki = Pki::new();
    let mut child = spawn_owned(&mut pki.gateway()).unwrap();
    let port = wait_for_gateway(&mut child, Duration::from_secs(15))
        .await
        .unwrap();
    let reader = pki.issue("reader.test", "reader.test", None);
    let operator = pki.issue("operator.test", "operator.test", None);
    let normal = TopologyRole::Normal;
    let mut authorized = session(port, &reader, "reader.test", normal).await.unwrap();
    let mut admin = session(port, &operator, "operator.test", normal)
        .await
        .unwrap();
    let reply = authorized.ask("echo", 31, b"over TLS").await.unwrap();
    assert_eq!(reply.header.frame_type, frame_type::REPLY);
    assert_eq!(reply.payload.as_ref(), b"over TLS");
    assert_denied(authorized.ask("cpu", 32, &[1]).await.unwrap());
    assert_denied(admin.ask("echo", 33, b"denied").await.unwrap());
    let metrics = AdminCommandV2::MetricsReport { req_id: 34 };
    assert!(matches!(
        authorized.admin(&metrics).await.unwrap(),
        AdminReplyV2::Failed { code: 13, .. }
    ));
    assert!(matches!(
        admin.admin(&metrics).await.unwrap(),
        AdminReplyV2::Metrics { .. }
    ));
    let deployed = admin
        .admin(&AdminCommandV2::DeployComponent {
            req_id: 36,
            component: ComponentDeploy {
                name: "state".into(),
                version: "1".into(),
                artifact: AdminArtifactRef::Jvm {
                    main_class: "parrot.protocol.jvm.RustTellStateFixture".into(),
                    coords: None,
                    uri: None,
                },
                instances: AdminInstancePolicy::Singleton,
                config: None,
            },
        })
        .await
        .unwrap();
    assert!(matches!(deployed, AdminReplyV2::Deployed { .. }));
    let path = "parrot://jvm-gw-1/user/state";
    let tell = |value| Frame::tell(path, "bin:parrot.test.State#v1", Bytes::from_static(value));
    authorized.send(tell(b"accepted")).await.unwrap();
    assert_eq!(
        authorized
            .ask("state", 37, &[])
            .await
            .unwrap()
            .payload
            .as_ref(),
        b"accepted"
    );
    admin.send(tell(b"unauthorized")).await.unwrap();
    // Complete a later command on the same connection before reading actor state.
    assert!(matches!(
        admin.admin(&metrics).await.unwrap(),
        AdminReplyV2::Metrics { .. }
    ));
    let mut forwarded = tell(b"forwarded");
    forwarded.header.hop_count = 1;
    authorized.send(forwarded).await.unwrap();
    let mut ask = Frame::ask(38, path, "bin:parrot.test.State#v1", Bytes::new(), None);
    ask.header.hop_count = 1;
    authorized.send(ask).await.unwrap();
    let denied = authorized.next_frame(Duration::from_secs(3)).await.unwrap();
    assert_eq!(denied.header.correlation_id, 38);
    assert_denied(denied);
    assert_eq!(
        authorized
            .ask("state", 39, &[])
            .await
            .unwrap()
            .payload
            .as_ref(),
        b"accepted"
    );
    let hub = pki.issue("hub.test", "hub.test", Some("hub"));
    assert!(session(port, &hub, "hub.test", TopologyRole::Hub)
        .await
        .is_ok());
    let rogue = Pki::new().issue("reader.test", "reader.test", None);
    // The client trusts the genuine gateway. Only the presented client chain differs.
    let rogue = TlsConfig {
        ca_pem: pki.ca.clone(),
        ..rogue
    };
    for (creds, name, role) in [
        (&operator, "reader.test", normal),
        (&reader, "reader.test", TopologyRole::Hub),
        (&hub, "hub.test", TopologyRole::Border),
        (&rogue, "reader.test", normal),
    ] {
        assert!(
            tokio::time::timeout(Duration::from_secs(3), session(port, creds, name, role))
                .await
                .unwrap()
                .is_err()
        );
    }
    assert!(
        tokio::time::timeout(Duration::from_secs(3), RawClient::connect(port))
            .await
            .unwrap()
            .is_err()
    );
    let reply = authorized.ask("echo", 35, b"still alive").await.unwrap();
    assert_eq!(reply.payload.as_ref(), b"still alive");
    child.kill().await.unwrap();
}

#[tokio::test]
#[ignore = "requires Java 21 and a built gateway; run make test-jvm-gateway"]
async fn authenticated_registration_checks_server_before_wire_and_authorizes_requests() {
    let pki = Pki::new();
    for (cn, san, claim, role, expect_hello, expect_echo) in [
        (
            "reader.test",
            "reader.test",
            "reader.test",
            TopologyRole::Normal,
            true,
            true,
        ),
        (
            "reader.test",
            "reader.test",
            "other.test",
            TopologyRole::Normal,
            true,
            false,
        ),
        (
            "reader.test",
            "reader.test",
            "reader.test",
            TopologyRole::Hub,
            true,
            false,
        ),
        (
            "other.test",
            "reader.test",
            "reader.test",
            TopologyRole::Normal,
            false,
            false,
        ),
        (
            "reader.test",
            "other.test",
            "reader.test",
            TopologyRole::Normal,
            false,
            false,
        ),
    ] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let acceptor = server_acceptor(&pki.issue(cn, san, None)).unwrap();
        let mut cmd = pki.gateway();
        cmd.env("PARROT_TLS_PEER", "reader.test")
            .arg(format!("parrot={}", listener.local_addr().unwrap()));
        let mut child = spawn_owned(&mut cmd).unwrap();
        tokio::time::timeout(Duration::from_secs(12), async {
            let (socket, _) = listener.accept().await.unwrap();
            let stream = match acceptor.accept(socket).await {
                Ok(stream) => stream,
                Err(_) if !expect_hello => return,
                Err(error) => panic!("valid certificate failed TLS: {error}"),
            };
            verify_node_identity(stream.get_ref().1.peer_certificates().unwrap(), "jvm-gw-1")
                .unwrap();
            let mut peer = RawClient {
                stream,
                buf: BytesMut::new(),
            };
            if !expect_hello {
                let mut first = [0];
                assert!(
                    !matches!(peer.stream.read(&mut first).await, Ok(1)),
                    "Wire data before certificate validation"
                );
                return;
            }
            let hello = peer.next_frame(Duration::from_secs(4)).await.unwrap();
            assert_eq!(hello.header.frame_type, frame_type::HANDSHAKE);
            assert_eq!(
                HandshakeBody::decode_tlv(&hello.payload).unwrap().node_id,
                "jvm-gw-1"
            );
            // Wire v1 permits a binary ACK with chosen_codec omitted.
            let mut ack = BytesMut::new();
            HandshakeBody {
                node_id: claim.into(),
                topology_role: role,
                ..Default::default()
            }
            .encode_tlv(&mut ack)
            .unwrap();
            peer.send(Frame::handshake_ack(ack.freeze())).await.unwrap();
            if expect_echo {
                let reply = peer.ask("echo", 42, b"registered").await.unwrap();
                assert_eq!(reply.header.frame_type, frame_type::REPLY);
                assert_eq!(reply.payload.as_ref(), b"registered");
                assert_denied(peer.ask("cpu", 43, &[1]).await.unwrap());
            } else {
                let mut byte = [0];
                assert!(
                    !matches!(peer.stream.read(&mut byte).await, Ok(1)),
                    "wire identity accepted"
                );
            }
        })
        .await
        .expect("registration case exceeded deadline");
        child.kill().await.unwrap();
    }
}
