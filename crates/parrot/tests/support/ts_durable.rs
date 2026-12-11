// SPDX-License-Identifier: AGPL-3.0-only
use super::durable_counter::open;
use std::{fs, path::Path, time::Duration};
use tokio::process::Command;

pub(super) async fn restart(source: &Path, build: &Path) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let creds =
        super::tls_test_nodes(&[("rust.test", "rust.test"), ("reader.test", "reader.test")]);
    for (name, bytes) in [
        ("ca", &creds[0].ca_pem),
        ("cert", &creds[0].cert_pem),
        ("key", &creds[0].key_pem),
        ("client-cert", &creds[1].cert_pem),
        ("client-key", &creds[1].key_pem),
    ] {
        fs::write(path.join(name), bytes).unwrap();
    }
    tokio::time::timeout(Duration::from_secs(40), async {
        for phase in ["commit", "retry"] {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", "lite_handshake_negotiation_with_rust", "--nocapture"])
                .env("PARROT_TS_DURABLE_TEST_PEER", path).env_remove("PARROT_TS_TEST_EXIT_AFTER_COMMIT").kill_on_drop(true);
            if phase == "commit" { command.env("PARROT_TS_TEST_EXIT_AFTER_COMMIT","1"); }
            let mut server = command.spawn().unwrap();
            while !path.join("port").is_file() {
                assert!(server.try_wait().unwrap().is_none(), "receiver exited before readiness");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let status = Command::new("node").arg(source.join("tests/durable_with_rust.mjs"))
                .arg(build).arg(path).arg(phase).kill_on_drop(true).status().await.unwrap();
            assert!(status.success(), "TypeScript {phase} failed");
            if phase == "commit" { assert_eq!(server.wait().await.unwrap().code(), Some(86)); }
            else { server.kill().await.unwrap(); }
            fs::remove_file(path.join("port")).unwrap();
        }
        let mut inbox = open(path).await;
        assert_eq!(inbox.handle().snapshot().state.as_ref(), &[10], "duplicate or lost business effect");
        inbox.close().await.unwrap();
        println!("LITE-DURABLE PASS counter 0 -> 7 before lost receipt -> 10 after restart, retry and next message");
    }).await.expect("TypeScript durable restart deadline");
}
