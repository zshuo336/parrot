// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::address::ActorRef;
use parrot_node::{NGetTotal, NInc, NTotal};
use parrot_remote::{tls::TlsConfig, NodeAddr, RemoteActorSystem, RemoteConfig};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};
use tokio::io::AsyncWriteExt;

type Publications = Arc<RwLock<HashMap<String, Vec<u8>>>>;

// An HTTPS origin selects the response by the verified bootstrap leaf.
async fn serve(identity: &TlsConfig, publications: Publications) -> String {
    let tls = parrot_remote::tls::server_acceptor(identity).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let tls = tls.clone();
            let publications = publications.clone();
            tokio::spawn(async move {
                let Ok(mut stream) = tls.accept(socket).await else {
                    return;
                };
                let certs = stream.get_ref().1.peer_certificates().unwrap();
                let body = publications.read().unwrap().iter().find_map(|(id, body)| {
                    parrot_remote::tls::verify_node_identity(certs, id)
                        .ok()
                        .map(|()| body.clone())
                });
                let mut request = String::new();
                BufReader::new(&mut stream)
                    .read_line(&mut request)
                    .await
                    .unwrap();
                assert_eq!(request, "GET /credentials HTTP/1.1\r\n");
                let (status, body) =
                    body.map_or(("403 Forbidden", vec![]), |body| ("200 OK", body));
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(header.as_bytes()).await.unwrap();
                stream.write_all(&body).await.unwrap();
                stream.shutdown().await.unwrap();
            });
        }
    });
    format!("https://localhost:{port}/credentials")
}

fn crl(issuer: &rcgen::Issuer<'_, rcgen::KeyPair>, number: u64, revoked: &[u64]) -> String {
    let this_update = rcgen::date_time_ymd(2020, 1, 1);
    rcgen::CertificateRevocationListParams {
        this_update,
        next_update: rcgen::date_time_ymd(2099, 1, 1),
        crl_number: number.into(),
        issuing_distribution_point: None,
        revoked_certs: revoked
            .iter()
            .map(|serial| rcgen::RevokedCertParams {
                serial_number: (*serial).into(),
                revocation_time: this_update,
                reason_code: None,
                invalidity_date: None,
            })
            .collect(),
        key_identifier_method: rcgen::KeyIdMethod::Sha256,
    }
    .signed_by(issuer)
    .unwrap()
    .pem()
    .unwrap()
}

fn publish(publications: &Publications, bootstrap: &str, rev: u64, tls: &TlsConfig, crl: &str) {
    let pem = |data: &[u8]| String::from_utf8(data.to_vec()).unwrap();
    let body = serde_json::to_vec(&serde_json::json!({
        "revision":rev, "cert_pem":pem(&tls.cert_pem), "key_pem":pem(&tls.key_pem),
        "ca_pem":pem(&tls.ca_pem) + crl,
    }))
    .unwrap();
    publications.write().unwrap().insert(bootstrap.into(), body);
}

async fn observe(log: &mut tokio::io::Lines<BufReader<tokio::process::ChildStderr>>, text: &str) {
    tokio::time::timeout(Duration::from_secs(12), async {
        while let Some(line) = log.next_line().await.unwrap() {
            if line.contains(text) {
                return;
            }
        }
        panic!("node exited before {text}");
    })
    .await
    .expect(text);
}

#[tokio::test]
async fn two_managed_nodes_rotate_online_and_catch_up_before_serving_after_restart() {
    let management = Fixture::new();
    let actors = Fixture::new();
    let (bootstrap_ca, bootstrap_issuer) = certificate_authority(&management);
    let (ca, issuer) = certificate_authority(&actors);
    let publications = Publications::default();
    let origin = node_credentials(
        &management,
        &bootstrap_ca,
        &bootstrap_issuer,
        "localhost",
        1,
    );
    let url = serve(&origin, publications.clone()).await;
    let first = crl(&issuer, 1, &[]);
    let next = crl(&issuer, 2, &[10, 11, 12]);
    let names = [
        ("alpha.test", "enrol-a.test"),
        ("beta.test", "enrol-b.test"),
    ];
    for (n, &(id, identity)) in names.iter().enumerate() {
        std::fs::create_dir(management.0.join(id)).unwrap();
        node_credentials(
            &management,
            &bootstrap_ca,
            &bootstrap_issuer,
            identity,
            n as u64 + 2,
        );
        let tls = node_credentials(&actors, &ca, &issuer, id, n as u64 + 10);
        publish(&publications, identity, 1, &tls, &first);
    }
    let command = |id: &str, identity: &str| {
        let mut cmd = management.command();
        cmd.env("PARROT_NODE_ID", id)
            .env("PARROT_ACTORS", "counter")
            .env("PARROT_SECURITY_MODE", "mtls")
            .env(
                "PARROT_TLS_CERT",
                management.0.join(format!("{identity}.crt")),
            )
            .env(
                "PARROT_TLS_KEY",
                management.0.join(format!("{identity}.key")),
            )
            .env("PARROT_TLS_CA", management.0.join("ca.pem"))
            .env("PARROT_TLS_FEED_URL", &url)
            .env("PARROT_TLS_FEED_STATE_DIR", management.0.join(id))
            .env("PARROT_TLS_FEED_INTERVAL_SECS", "1")
            .stderr(Stdio::piped());
        cmd
    };
    let mut alpha = command(names[0].0, names[0].1).spawn().unwrap();
    let mut log = BufReader::new(alpha.stderr.take().unwrap()).lines();
    let addr = NodeAddr::tcp(
        names[0].0,
        exited_or_ready(&mut alpha).await.unwrap().parse().unwrap(),
    );
    let mut beta = command(names[1].0, names[1].1).spawn().unwrap();
    exited_or_ready(&mut beta).await.unwrap();
    beta.kill().await.unwrap();
    finish(&mut beta).await;

    let tls = |id, serial| node_credentials(&actors, &ca, &issuer, id, serial);
    let old = RemoteActorSystem::new(
        RemoteConfig::tcp("operator.test", None).with_mtls(tls("operator.test", 12), []),
        Arc::new(EmptyLookup),
    )
    .unwrap();
    old.start().await.unwrap();
    old.connect(&addr).await.unwrap();
    let link = old.links_snapshot().await[0].1.clone();
    let wait = Duration::from_secs(3);
    let path = "parrot://alpha.test/user/counter";
    let counter = old.remote_ref(path).unwrap();
    counter
        .deliver_with_ack(Box::new(NInc(7)), wait)
        .await
        .unwrap();
    let alpha_new = tls(names[0].0, 20);
    let mut invalid = alpha_new.clone();
    invalid.key_pem = tls(names[0].0, 21).key_pem;
    publish(&publications, names[0].1, 2, &invalid, &next);
    observe(&mut log, "credential feed update rejected").await;
    assert!(!link.is_closed());
    counter
        .deliver_with_ack(Box::new(NInc(5)), wait)
        .await
        .unwrap();

    publish(&publications, names[0].1, 2, &alpha_new, &next);
    publish(&publications, names[1].1, 2, &tls(names[1].0, 22), &next);
    observe(&mut log, "applied credential feed revision 2").await;
    tokio::time::timeout(wait, link.closed()).await.unwrap();
    assert!(old.connect(&addr).await.is_err());
    let mut fresh_tls = tls("operator.test", 23);
    fresh_tls.ca_pem.extend(next.as_bytes());
    let fresh = RemoteActorSystem::new(
        RemoteConfig::tcp("operator.test", None).with_mtls(fresh_tls, []),
        Arc::new(EmptyLookup),
    )
    .unwrap();
    fresh.start().await.unwrap();
    fresh.connect(&addr).await.unwrap();
    let counter = fresh.remote_ref(path).unwrap();
    let value = counter
        .send_with_timeout(Box::new(NGetTotal), Some(wait))
        .await
        .unwrap();
    assert_eq!(value.downcast_ref::<NTotal>().unwrap().0, 12);
    let current_link = fresh.links_snapshot().await[0].1.clone();
    publish(&publications, names[0].1, 3, &alpha_new, &first);
    observe(&mut log, "current, consistent CRL").await;
    assert!(!current_link.is_closed());
    counter
        .deliver_with_ack(Box::new(NInc(1)), wait)
        .await
        .unwrap();

    let mut beta = command(names[1].0, names[1].1).spawn().unwrap();
    let beta_addr = NodeAddr::tcp(
        names[1].0,
        exited_or_ready(&mut beta).await.unwrap().parse().unwrap(),
    );
    assert!(old.connect(&beta_addr).await.is_err());
    fresh.connect(&beta_addr).await.unwrap();
    let beta_counter = fresh.remote_ref("parrot://beta.test/user/counter").unwrap();
    beta_counter
        .deliver_with_ack(Box::new(NInc(9)), wait)
        .await
        .unwrap();
    let value = beta_counter
        .send_with_timeout(Box::new(NGetTotal), Some(wait))
        .await
        .unwrap();
    assert_eq!(value.downcast_ref::<NTotal>().unwrap().0, 9);
    let mut health = command(names[1].0, names[1].1);
    health.env("PARROT_BIND", beta_addr.addr.to_string());
    assert!(probe(health).await);
    fresh.shutdown().await.unwrap();
    old.shutdown().await.unwrap();
    for child in [&mut alpha, &mut beta] {
        child.kill().await.unwrap();
        finish(child).await;
    }
    // The higher publication revision still contains the older CRL. A fresh
    // process must compare it to the accepted on-disk issuer watermark.
    let mut stale = command(names[0].0, names[0].1).spawn().unwrap();
    assert!(exited_or_ready(&mut stale).await.is_none());
    assert!(!finish(&mut stale).await.success());
    let mut diagnostic = String::new();
    stale
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut diagnostic)
        .await
        .unwrap();
    assert!(
        diagnostic.contains("current, consistent CRL"),
        "{diagnostic}"
    );
    publish(&publications, names[0].1, 3, &alpha_new, &next);
    let mut recovered = command(names[0].0, names[0].1).spawn().unwrap();
    exited_or_ready(&mut recovered).await.unwrap();
    recovered.kill().await.unwrap();
    finish(&mut recovered).await;
}
