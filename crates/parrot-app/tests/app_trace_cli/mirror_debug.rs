// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use serde_json::Value;

async fn invoke(case: &Case, source: &str, command: &[&str]) -> std::process::Output {
    let mut args = vec!["mirror-debug", "--socket", "debug.sock", source];
    args.extend(command);
    tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "fixture_command",
            "--test-threads=1",
            "--nocapture",
        ])
        .env(
            "PARROT_TRACE_TEST_ARGS",
            serde_json::to_string(&args).unwrap(),
        )
        .current_dir(case.dir.path())
        .kill_on_drop(true)
        .output()
        .await
        .unwrap()
}

async fn control(case: &Case, command: &[&str]) -> Value {
    let output = invoke(case, "/user/primary", command).await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let row = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .find(|line| line.starts_with('{'))
        .unwrap()
        .to_owned();
    use std::io::Write;
    let mut journal = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(case.path("controls.jsonl"))
        .unwrap();
    writeln!(journal, "{}", serde_json::json!({"command": command, "reply":serde_json::from_str::<Value>(&row).unwrap()})).unwrap();
    serde_json::from_str(&row).unwrap()
}

async fn waiting(case: &Case) -> Value {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let state = control(case, &["inspect"]).await;
            if state["playback"]["waiting_type"].is_string() {
                return state;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("shadow did not reach the breakpoint")
}

async fn wait_ledger(case: &Case, line: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !case.text("shadow.log").lines().any(|s| s == line) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("shadow did not reach the expected value");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_controls_a_bounded_shadow_while_tcp_primary_keeps_serving() {
    let case = Case::new("");
    let mut manifest = String::from("name='trace-case'\nversion='1.0.0'\n[[mirrors]]\nsource='primary'\nshadow='shadow'\ncapacity=2\ndelivery_timeout_ms=100\n");
    for role in ["primary", "shadow"] {
        manifest.push_str(&format!("[[components]]\nname='{role}'\nengine='parrot'\nartifact={{Props={{factory='example.replay-counter'}}}}\n[components.config]\njournal='{}'\n",case.path(&format!("{role}.log")).display()));
        if role == "shadow" {
            manifest.push_str("publish_state=true\n");
        }
    }
    manifest.push_str("[config_overlay.remote.node]\nbind='127.0.0.1:0'\n[config_overlay.thread]\nshared_pool_size=2\nshared_burst_workers_max=0\n");
    std::fs::write(case.path("app.toml"), manifest).unwrap();
    let mut host = case.start(&["--mirror-debug-socket", "debug.sock"]);
    let client = client(&case.ready(&mut host).await).await;
    let actor = client.remote_ref("parrot://app-host/user/primary").unwrap();
    let ask = |delta| {
        let actor = actor.clone_boxed();
        async move {
            actor
                .send(Box::new(counter::Count(delta)))
                .await
                .unwrap()
                .downcast::<counter::Count>()
                .unwrap()
                .0
        }
    };
    assert_eq!(control(&case, &["pause"]).await["playback"]["paused"], true);
    for (source, command, expected) in [
        ("/user/shadow", &["resume"][..], "unknown mirror source"),
        (
            "/user/primary",
            &["step"][..],
            "step requires a paused copy",
        ),
        ("/user/primary", &["slow", "60001"][..], "delay must be"),
    ] {
        let output = invoke(&case, source, command).await;
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(expected));
    }
    assert_eq!(ask(1).await, 1);
    assert_eq!(ask(2).await, 3);
    assert_eq!(ask(3).await, 6);
    let held = waiting(&case).await;
    assert_eq!(held["business_state"]["value"], "0");
    let view = held["business_state"]["view_id"].as_str().unwrap();
    assert_eq!(held["enqueued"], 2);
    assert_eq!(held["full"], 1);
    assert_eq!(
        held["playback"]["waiting_type"],
        "bin:example.ReplayCount#v1"
    );
    assert_eq!(held["playback"]["released"], 0);
    assert_eq!(case.text("shadow.log"), "started\n");
    control(&case, &["step"]).await;
    wait_ledger(&case, "value 1").await;
    let stepped = control(&case, &["inspect", view]).await;
    assert_eq!(stepped["playback"]["released"], 1);
    assert_eq!(stepped["business_state"]["value"], "1");
    assert_eq!(ask(4).await, 10);
    let start = tokio::time::Instant::now();
    control(&case, &["slow", "350"]).await;
    wait_ledger(&case, "value 3").await;
    assert!(start.elapsed() >= Duration::from_millis(350));
    control(&case, &["resume"]).await;
    wait_ledger(&case, "value 7").await;
    control(&case, &["pause"]).await;
    assert_eq!(ask(5).await, 15);
    let state = waiting(&case).await;
    assert_eq!(state["business_state"]["value"], "7");
    assert_eq!(state["playback"]["released"], 3);
    assert_eq!(state["timed_out"], 0);
    client.shutdown().await.unwrap();
    case.signal(&host);
    assert!(case.wait(&mut host).await, "{}", case.text("stderr.log"));
    assert!(!case.path("debug.sock").exists());
    assert_eq!(case.text("shadow.log"),"started\nhandling 1\nvalue 1\nhandling 2\nvalue 3\nhandling 4\nvalue 7\nstopped\ndisposed\n");
    assert!(case
        .text("primary.log")
        .ends_with("value 15\nstopped\ndisposed\n"));

    // Restart the same actor paths. An old inspection token cannot select
    // the next shadow, even when that shadow also publishes a counter.
    for publish in [true, false] {
        if !publish {
            let manifest = case.text("app.toml").replace("publish_state=true\n", "");
            std::fs::write(case.path("app.toml"), manifest).unwrap();
        }
        if case.path("ready").exists() {
            std::fs::remove_file(case.path("ready")).unwrap();
        }
        let mut next = case.start(&["--mirror-debug-socket", "debug.sock"]);
        case.ready(&mut next).await;
        let stale = invoke(&case, "/user/primary", &["inspect", view]).await;
        assert!(!stale.status.success());
        assert!(String::from_utf8_lossy(&stale.stderr).contains("view no longer matches"));
        let state = control(&case, &["inspect"]).await;
        if publish {
            assert_eq!(state["business_state"]["value"], "0");
            let replacement = state["business_state"]["view_id"].as_str().unwrap();
            assert_ne!(replacement, view);
        } else {
            assert_eq!(state.get("business_state"), Some(&Value::Null));
        }
        case.signal(&next);
        assert!(case.wait(&mut next).await, "{}", case.text("stderr.log"));
    }
}
