// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::process::{Child, Command};

const CHILD_DIR: &str = "PARROT_TEST_MIRROR_EXIT_DIR";
struct PausedDecode;
parrot_api::message::inventory::submit! { parrot_api::message::CodecRegistration {
    type_key: "bin:app.mirror.exit#v1", type_id: std::any::TypeId::of::<PausedDecode>(),
    encode: |_| Ok(vec![40]),
    decode: |bytes| {
        if bytes != [40] { return Err("invalid mirror test value".into()); }
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let dir = PathBuf::from(std::env::var_os(CHILD_DIR).ok_or("not the CLI child")?);
        let index = COUNT.fetch_add(1, Ordering::Relaxed);
        std::fs::write(dir.join(format!("decoder-{index}")), []).map_err(|e| e.to_string())?;
        tokio::task::block_in_place(|| {
            let start = std::time::Instant::now();
            while !dir.join("release").exists() {
                if start.elapsed() > Duration::from_secs(12) { return Err("controller did not release decoder".to_owned()); }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        })?;
        Ok(Box::new(Work(40)) as BoxedMessage)
    }
}}

impl Drop for Observer {
    fn drop(&mut self) {
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            static DROPS: AtomicUsize = AtomicUsize::new(0);
            let dir = PathBuf::from(dir);
            let index = DROPS.fetch_add(1, Ordering::Relaxed);
            let released = dir.join("release").exists();
            std::fs::write(dir.join(format!("retired-{index}")), released.to_string()).unwrap();
        }
    }
}

async fn wait_file(path: &Path, child: &mut Child) {
    tokio::time::timeout(Duration::from_secs(6), async {
        while !path.is_file() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "CLI exited before {path:?}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out waiting for {path:?}: {:?}",
            std::fs::read_dir(path.parent().unwrap())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>()
        )
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn sigterm_waits_for_mirror_before_retiring_actors() {
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        let args = ["run", "--manifest", "app.toml", "--bind", "127.0.0.1:0"];
        let error = parrot_app::cli::execute(args.map(Into::into))
            .await
            .unwrap_err();
        std::fs::write(PathBuf::from(dir).join("cli-error"), error.to_string()).unwrap();
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let mut app = manifest();
    app.config_overlay = Some(toml::from_str("[thread]\nshutdown_timeout_ms = 200").unwrap());
    std::fs::write(dir.join("app.toml"), app.to_toml().unwrap()).unwrap();
    let ready = dir.join("ready");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "retirement::cli::sigterm_waits_for_mirror_before_retiring_actors",
            "--nocapture",
        ])
        .env(CHILD_DIR, dir)
        .env("PARROT_APP_READY_FILE", &ready)
        .env_remove("PARROT_CONFIG")
        .current_dir(dir)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_file(&ready, &mut child).await;
    let peer = Host::new();
    peer.remote.start().await.unwrap();
    let endpoint = std::fs::read_to_string(ready)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    peer.remote
        .connect(&NodeAddr::tcp("app-host", endpoint))
        .await
        .unwrap();
    peer.remote
        .remote_ref("parrot://app-host/user/primary")
        .unwrap()
        .deliver(Box::new(PausedDecode))
        .await
        .unwrap();
    wait_file(&dir.join("decoder-1"), &mut child).await;
    assert!(Command::new("kill")
        .args(["-TERM", &child.id().unwrap().to_string()])
        .status()
        .await
        .unwrap()
        .success());
    // Hold both callbacks across the configured retirement deadline.
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(child.try_wait().unwrap().is_none());
    std::fs::write(dir.join("release"), []).unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    let error = std::fs::read_to_string(dir.join("cli-error")).unwrap();
    assert!(error.contains("mirror retirement timed out"), "{error}");
    for index in 0..2 {
        assert_eq!(
            std::fs::read_to_string(dir.join(format!("retired-{index}"))).unwrap(),
            "true",
            "actor retired while decoder still held"
        );
    }
    peer.close().await;
}
