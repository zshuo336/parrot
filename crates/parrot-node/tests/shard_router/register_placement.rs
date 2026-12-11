// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::{Child, ChildStderr, ChildStdout};

struct Host {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
    errors: Lines<BufReader<ChildStderr>>,
    file: PathBuf,
}
impl Host {
    async fn start(
        binary: &str,
        config: &Path,
        members: [&NodeAddr; 2],
        directory: &NodeAddr,
    ) -> Self {
        let file = config.with_extension("placement.toml");
        write_placement(&file, &[&members[0].node_id]);
        let inventory = members
            .map(|m| format!("tcp://{}@{}", m.node_id, m.addr))
            .join(",");
        let mut child = command(binary, config, members[0], directory)
            .env("PARROT_SHARD_MEMBERS", inventory)
            .args(["serve", "--placement"])
            .arg(&file)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let errors = BufReader::new(child.stderr.take().unwrap()).lines();
        let mut host = Self {
            child,
            lines,
            errors,
            file,
        };
        host.wait_for("SHARDED_REGISTER_READY=").await;
        host
    }
    async fn wait_for(&mut self, marker: &str) {
        tokio::time::timeout(WAIT, async {
            while let Some(line) = self.lines.next_line().await.unwrap() {
                if line.starts_with(marker) {
                    return;
                }
            }
            panic!("host exited before {marker}");
        })
        .await
        .expect("register host did not acknowledge control");
    }
    async fn place(&mut self, ids: &[&str]) {
        write_placement(&self.file, ids);
        self.signal(libc::SIGHUP);
        self.wait_for("SHARDED_REGISTER_PLACEMENT_APPLIED").await;
    }
    async fn reject_unknown_member(&mut self) {
        write_placement(&self.file, &["unlisted.test"]);
        self.signal(libc::SIGHUP);
        tokio::time::timeout(WAIT, async {
            while let Some(line) = self.errors.next_line().await.unwrap() {
                if line.contains("unknown shard member unlisted.test") {
                    return;
                }
            }
            panic!("missing invalid placement diagnostic");
        })
        .await
        .unwrap();
    }
    fn signal(&self, signal: libc::c_int) {
        assert_eq!(
            unsafe {
                libc::kill(
                    self.child.id().expect("running host") as libc::pid_t,
                    signal,
                )
            },
            0
        );
    }
    async fn stop(mut self, signal: libc::c_int) {
        self.signal(signal);
        assert!(tokio::time::timeout(WAIT, self.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
    }
}
fn write_placement(path: &Path, ids: &[&str]) {
    let next = path.with_extension("next");
    std::fs::write(&next, format!("members={ids:?}\n")).unwrap();
    std::fs::rename(next, path).unwrap();
}
async fn observed(authority: &OwnershipClusterClient, node: &str, value: &[u8]) -> (u64, u64) {
    let status = authority
        .read_value("/shards/register/account", WAIT)
        .await
        .unwrap();
    let OwnershipStatus::Applied {
        outcome:
            OwnershipOutcome::ValueObserved {
                ownership: Some(owner),
                value: Some(saved),
            },
        ..
    } = status
    else {
        panic!("missing committed register state: {status:?}")
    };
    assert_eq!(owner.holder.as_deref(), Some(node));
    assert_eq!(&saved.value[..], value);
    (owner.generation, saved.revision)
}
pub(super) async fn round_trip(
    binary: &str,
    configs: &[PathBuf],
    members: [&NodeAddr; 2],
    directory: &NodeAddr,
    authority: &OwnershipClusterClient,
) {
    let [a, b] = members;
    let entry = a.node_id.as_str();
    let client = &configs[1];
    let mut old = Host::start(binary, &configs[0], members, directory).await;
    let mut new = Host::start(binary, &configs[2], members, directory).await;
    let read = ["read", entry, "account"];
    invoke(
        binary,
        client,
        a,
        directory,
        &["write", entry, "account", "first", "none", "before"],
    )
    .await;
    let (first, rev1) = observed(authority, entry, b"before").await;
    old.reject_unknown_member().await;
    assert!(invoke(binary, client, a, directory, &read)
        .await
        .contains("before"));
    assert_eq!(observed(authority, entry, b"before").await, (first, rev1));
    old.place(&[&b.node_id]).await;
    new.place(&[&b.node_id]).await;
    assert!(invoke(binary, client, a, directory, &read)
        .await
        .contains("before"));
    let (second, prior) = observed(authority, &b.node_id, b"before").await;
    assert!(second > first);
    assert_eq!(prior, rev1);
    invoke(
        binary,
        client,
        a,
        directory,
        &[
            "write",
            entry,
            "account",
            "second",
            &rev1.to_string(),
            "after-switch",
        ],
    )
    .await;
    let (_, rev2) = observed(authority, &b.node_id, b"after-switch").await;
    assert!(rev2 > rev1);

    new.place(&[entry]).await;
    old.place(&[entry]).await;
    assert!(invoke(binary, client, a, directory, &read)
        .await
        .contains("after-switch"));
    let (third, restored) = observed(authority, entry, b"after-switch").await;
    assert!(third > second);
    assert_eq!(restored, rev2);
    assert!(rejected(
        binary,
        client,
        a,
        directory,
        &[
            "write",
            entry,
            "account",
            "stale",
            &rev1.to_string(),
            "discarded"
        ]
    )
    .await
    .contains("ValueRevisionConflict"));
    assert_eq!(
        observed(authority, entry, b"after-switch").await,
        (third, rev2)
    );
    invoke(
        binary,
        client,
        a,
        directory,
        &[
            "write",
            entry,
            "account",
            "third",
            &rev2.to_string(),
            "after-rollback",
        ],
    )
    .await;
    let (_, rev3) = observed(authority, entry, b"after-rollback").await;
    assert!(rev3 > rev2);
    eprintln!(
        "register round trip: {first}/{rev1} -> {second}/{rev2} -> {third}/{rev3}; after-rollback"
    );
    old.place(&[]).await;
    new.place(&[]).await;
    assert!(owner(authority, "/shards/register/account")
        .await
        .unwrap()
        .holder
        .is_none());
    assert!(!invoke_output(binary, client, a, directory, &read)
        .await
        .status
        .success());
    old.place(&[entry]).await;
    new.place(&[entry]).await;
    assert!(invoke(binary, client, a, directory, &read)
        .await
        .contains("after-rollback"));
    let (reopened, revision) = observed(authority, entry, b"after-rollback").await;
    assert!(reopened > third);
    assert_eq!(revision, rev3);
    old.stop(libc::SIGTERM).await;
    assert!(owner(authority, "/shards/register/account")
        .await
        .unwrap()
        .holder
        .is_none());
    new.stop(libc::SIGINT).await;
}
