// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::error::{decode_err_payload, ErrCode};
use parrot_remote::handshake::TopologyRole;
use parrot_remote::tls::{client_connector, server_acceptor, verify_node_identity, TlsConfig};
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;

#[path = "completion.rs"]
mod completion;
#[path = "full_frames.rs"]
mod full_frames;

struct Pki {
    directory: tempfile::TempDir,
    ca: Vec<u8>,
    issuer: Issuer<'static, KeyPair>,
}

impl Pki {
    fn new() -> Self {
        Self::named("gateway test CA")
    }

    fn named(name: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let mut params = CertificateParams::default();
        params.distinguished_name.push(DnType::CommonName, name);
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
        self.issue_serial(name, dns, role, None)
    }

    fn issue_serial(
        &self,
        name: &str,
        dns: &str,
        role: Option<&str>,
        serial: Option<u64>,
    ) -> TlsConfig {
        self.issue_for(name, dns, role, serial, None)
    }

    fn issue_for(
        &self,
        name: &str,
        dns: &str,
        role: Option<&str>,
        serial: Option<u64>,
        purpose: Option<rcgen::ExtendedKeyUsagePurpose>,
    ) -> TlsConfig {
        let mut params = CertificateParams::new(vec![dns.to_owned()]).unwrap();
        params.serial_number = serial.map(Into::into);
        params.extended_key_usages = purpose.into_iter().collect();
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

    fn bundle(&self, serial: u64, number: u64) -> Vec<u8> {
        self.bundle_until(serial, number, 2099)
    }

    fn bundle_until(&self, serial: u64, number: u64, until: i32) -> Vec<u8> {
        use rcgen::{
            date_time_ymd, CertificateRevocationListParams, KeyIdMethod, RevokedCertParams,
        };
        let issued = date_time_ymd(2020, 1, 1);
        let crl = CertificateRevocationListParams {
            this_update: issued,
            next_update: date_time_ymd(until, 1, 1),
            crl_number: number.into(),
            issuing_distribution_point: None,
            key_identifier_method: KeyIdMethod::Sha256,
            revoked_certs: vec![RevokedCertParams {
                serial_number: serial.into(),
                revocation_time: issued,
                reason_code: None,
                invalidity_date: None,
            }],
        }
        .signed_by(&self.issuer)
        .unwrap()
        .pem()
        .unwrap();
        [self.ca.as_slice(), crl.as_bytes()].concat()
    }

    fn gateway(&self) -> Command {
        self.gateway_for(120)
    }

    fn gateway_for(&self, lifetime_seconds: u64) -> Command {
        let creds = self.issue("jvm-gw-1", "jvm-gw-1", None);
        let mut cmd = gateway_command(lifetime_seconds).unwrap();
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
    session_with_hello(
        port,
        credentials,
        HandshakeBody {
            node_id: name.into(),
            topology_role: role,
            ..Default::default()
        },
    )
    .await
}

async fn session_with_hello(
    port: u16,
    credentials: &TlsConfig,
    hello: HandshakeBody,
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
    RawClient::handshake(stream, hello).await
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
async fn required_crls_are_checked_before_publishing_a_listener() {
    let pki = Pki::new();
    let impostor = Pki::new(); // same issuer name, different signing key
    let forged = impostor.bundle(13, 1);
    let bad_signature = [pki.ca.as_slice(), &forged[impostor.ca.len()..]].concat();
    let duplicated = pki.bundle(99, 1);
    for (bundle, reason) in [
        (pki.ca.clone(), "required CRL missing"),
        (pki.bundle_until(13, 1, 2021), "expected a current full CRL"),
        (bad_signature, "unverified CRL signature"),
        (
            [duplicated.as_slice(), &duplicated[pki.ca.len()..]].concat(),
            "duplicate CRL issuer",
        ),
    ] {
        let mut cmd = pki.gateway();
        cmd.env("PARROT_TLS_REQUIRE_CRL", "true")
            .stderr(Stdio::piped());
        std::fs::write(pki.directory.path().join("ca.pem"), bundle).unwrap();
        let child = spawn_owned(&mut cmd).unwrap();
        let out = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stdout).contains("PARROT_JVM_PORT="));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(reason),
            "expected rejection: {reason}"
        );
    }
}

#[cfg(unix)]
async fn reload(child: &Child, log: &std::path::Path, success: bool) {
    let offset = std::fs::metadata(log).unwrap().len() as usize;
    assert!(Command::new("kill")
        .arg("-HUP")
        .arg(child.id().unwrap().to_string())
        .status()
        .await
        .unwrap()
        .success());
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let bytes = std::fs::read(log).unwrap();
            let tail = String::from_utf8_lossy(&bytes[offset..]);
            if let Some(line) = tail.lines().find(|l| l.starts_with("[parrot-jvm] mTLS ")) {
                eprintln!("{line}");
                assert_eq!(line.contains("credentials reloaded"), success, "{line}");
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("gateway did not acknowledge HUP");
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires Java 21 and a built gateway; run make test-jvm-gateway"]
async fn registration_redials_only_a_current_upstream_after_reload() {
    let pki = Pki::new();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let dir = pki.directory.path();
    let log = dir.join("register.log");
    let mut cmd = pki.gateway();
    cmd.env("PARROT_TLS_PEER", "reader.test")
        .env("PARROT_TLS_REQUIRE_CRL", "true")
        .arg(format!("parrot={}", listener.local_addr().unwrap()))
        .stderr(std::fs::File::create(&log).unwrap());
    std::fs::write(dir.join("ca.pem"), pki.bundle(99, 1)).unwrap();
    let client_only = pki.issue_for(
        "jvm-gw-1",
        "jvm-gw-1",
        None,
        Some(17),
        Some(rcgen::ExtendedKeyUsagePurpose::ClientAuth),
    );
    std::fs::write(dir.join("cert.pem"), client_only.cert_pem).unwrap();
    std::fs::write(dir.join("key.pem"), client_only.key_pem).unwrap();
    let mut child = spawn_owned(&mut cmd).unwrap();
    let old = pki.issue_serial("reader.test", "reader.test", None, Some(13));
    let fresh = pki.issue_serial("reader.test", "reader.test", None, Some(14));
    tokio::time::timeout(Duration::from_secs(20), async {
        for step in 0..3 {
            let credentials = if step == 2 { &fresh } else { &old };
            let (socket, _) = listener.accept().await.unwrap();
            let stream = match server_acceptor(credentials).unwrap().accept(socket).await {
                Ok(stream) => stream,
                Err(_) if step == 1 => continue,
                Err(e) => panic!("registration TLS failed: {e}"),
            };
            let mut peer = RawClient {
                stream,
                buf: BytesMut::new(),
            };
            if step == 1 {
                let mut byte = [0];
                assert!(
                    !matches!(peer.stream.read(&mut byte).await, Ok(1)),
                    "revoked server received Wire data"
                );
                continue;
            }
            let hello = peer.next_frame(Duration::from_secs(3)).await.unwrap();
            assert_eq!(hello.header.frame_type, frame_type::HANDSHAKE);
            let mut ack = BytesMut::new();
            HandshakeBody {
                node_id: "reader.test".into(),
                ..Default::default()
            }
            .encode_tlv(&mut ack)
            .unwrap();
            peer.send(Frame::handshake_ack(ack.freeze())).await.unwrap();
            let reply = peer.ask("echo", 8, b"registered").await.unwrap();
            assert_eq!(reply.payload.as_ref(), b"registered");
            if step == 0 {
                std::fs::write(dir.join("ca.pem"), pki.bundle(13, 2)).unwrap();
                reload(&child, &log, true).await;
                let mut byte = [0];
                assert!(!matches!(peer.stream.read(&mut byte).await, Ok(1)));
            }
        }
    })
    .await
    .expect("registration did not recover after rotation");
    child.kill().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires Java 21 and a built gateway; run make test-jvm-gateway"]
async fn live_rotation_retires_old_links_and_preserves_last_good_credentials() {
    let pki = Pki::new();
    let fresh_ca = Pki::named("replacement CA");
    let dir = pki.directory.path();
    let log = dir.join("gateway.log");
    let mut cmd = pki.gateway();
    cmd.stderr(std::fs::File::create(&log).unwrap());
    let mut child = spawn_owned(&mut cmd).unwrap();
    let port = wait_for_gateway(&mut child, Duration::from_secs(15))
        .await
        .unwrap();
    let old = pki.issue_serial("reader.test", "reader.test", None, Some(13));
    let role = TopologyRole::Normal;
    let mut live = session(port, &old, "reader.test", role).await.unwrap();
    assert_eq!(
        live.ask("echo", 1, b"before")
            .await
            .unwrap()
            .payload
            .as_ref(),
        b"before"
    );

    let new_server = fresh_ca.issue_for(
        "jvm-gw-1",
        "jvm-gw-1",
        None,
        Some(31),
        Some(rcgen::ExtendedKeyUsagePurpose::ServerAuth),
    );
    std::fs::write(dir.join("key.pem"), &new_server.key_pem).unwrap();
    reload(&child, &log, false).await;
    assert_eq!(
        live.ask("echo", 2, b"still old")
            .await
            .unwrap()
            .payload
            .as_ref(),
        b"still old"
    );

    // Two roots with distinct subjects: the candidate server's chain also
    // requires an applicable, signed CRL, even though only the old client is revoked.
    let bundle = [pki.bundle(13, 2), fresh_ca.bundle(99, 1)].concat();
    std::fs::write(dir.join("cert.pem"), &new_server.cert_pem).unwrap();
    std::fs::write(dir.join("ca.pem"), &bundle).unwrap();
    reload(&child, &log, true).await;
    let mut byte = [0u8; 1];
    assert!(!matches!(
        tokio::time::timeout(Duration::from_secs(3), live.stream.read(&mut byte))
            .await
            .unwrap(),
        Ok(1)
    ));
    // Trust only the new server CA; refusal of the old reader must come from
    // client certificate verification. The new certificate uses the same name.
    let old = TlsConfig {
        ca_pem: fresh_ca.ca.clone(),
        ..old
    };
    assert!(session(port, &old, "reader.test", role).await.is_err());
    let new_reader = TlsConfig {
        ca_pem: fresh_ca.ca.clone(),
        ..pki.issue_serial("reader.test", "reader.test", None, Some(14))
    };
    let mut live = session(port, &new_reader, "reader.test", role)
        .await
        .unwrap();
    assert_eq!(
        live.ask("echo", 3, b"after")
            .await
            .unwrap()
            .payload
            .as_ref(),
        b"after"
    );
    let admin = TlsConfig {
        ca_pem: fresh_ca.ca.clone(),
        ..pki.issue("operator.test", "operator.test", None)
    };
    assert!(matches!(
        session(port, &admin, "operator.test", role)
            .await
            .unwrap()
            .admin(&AdminCommandV2::MetricsReport { req_id: 9 })
            .await
            .unwrap(),
        AdminReplyV2::Metrics { .. }
    ));

    for rejected in [
        [pki.ca.clone(), fresh_ca.bundle(99, 1)].concat(),
        [pki.bundle(99, 1), fresh_ca.bundle(99, 1)].concat(),
        [pki.bundle(99, 2), fresh_ca.bundle(99, 1)].concat(),
    ] {
        std::fs::write(dir.join("ca.pem"), rejected).unwrap();
        reload(&child, &log, false).await;
        assert!(session(port, &old, "reader.test", role).await.is_err());
        assert_eq!(
            live.ask("echo", 4, b"preserved")
                .await
                .unwrap()
                .payload
                .as_ref(),
            b"preserved"
        );
    }
    child.kill().await.unwrap();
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
