// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::errors::ActorError;
use parrot_api::trace::{SpanGuard, SpanKind, SpanStatus};
use parrot_app::debug::{TraceExportConfig, TraceExportEnd, TraceExporter};
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receiver_exit_before_and_after_commit_has_the_same_unconfirmed_ask() {
    for phase in ["reply", "graceful", "kill-before", "kill-after"] {
        exercise(phase).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an independently owned Python Ray cluster"]
async fn public_ray_gateway_retires_worker_after_disconnected_ask() {
    exercise("ray-graceful").await;
}

async fn exercise(phase: &str) {
    let case = Case::new("");
    let outgoing = Collector::new(200).await;
    let incoming = Collector::new(200).await;
    let python = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../interop/python");
    let mut receiver = tokio::process::Command::new("python3")
        .arg(python.join("tests/support/exiting_ask_receiver.py"))
        .arg(case.dir.path())
        .arg(&incoming.url)
        .arg(phase)
        .env("PYTHONPATH", python)
        .env("PARROT_NODE_ID", "exit-receiver")
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(case.path("stderr.log")).unwrap())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdout = tokio::io::BufReader::new(receiver.stdout.take().unwrap()).lines();
    let port: u16 = tokio::time::timeout(Duration::from_secs(45), async {
        while let Some(line) = stdout.next_line().await.unwrap() {
            if let Some(port) = line.strip_prefix("RAY_GW_PORT=") {
                return port.parse().unwrap();
            }
        }
        panic!("gateway stopped before listen: {}", case.text("stderr.log"));
    })
    .await
    .expect("gateway listener port");
    let client = client_at("exit-receiver", &format!("127.0.0.1:{port}")).await;
    let actor = client
        .remote_ref("parrot://exit-receiver/user/counter")
        .unwrap();
    let mut config = TraceExportConfig::new(&outgoing.url, "exit-caller");
    config.allow_insecure_http = true;
    let mut exporter = TraceExporter::start(config).unwrap();
    let root = exporter.root();
    let request = tokio::spawn(async move {
        root.scope(async {
            let guard = SpanGuard::current(SpanKind::Application, "/caller/ask");
            let result = actor.send(Box::new(counter::Count(7))).await;
            guard.finish(if result.is_ok() {
                SpanStatus::Ok
            } else {
                SpanStatus::Error
            });
            result.map(|reply| reply.downcast::<counter::Count>().unwrap().0)
        })
        .await
    });
    let killed = phase.starts_with("kill-");
    if phase != "reply" {
        tokio::time::timeout(Duration::from_secs(8), async {
            while !case.path("barrier").exists() {
                assert!(!request.is_finished(), "{phase}: early result");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("receiver reached the commit barrier");
        if killed {
            receiver.start_kill().unwrap();
        } else {
            case.signal(&receiver);
        }
    }
    let response = tokio::time::timeout(Duration::from_secs(5), request)
        .await
        .expect("caller must resolve when the receiver link closes")
        .unwrap();
    let outcome = if phase == "reply" {
        let count = response.unwrap();
        assert_eq!(count, 7);
        case.signal(&receiver);
        serde_json::json!({"reply": count})
    } else {
        let err = response.unwrap_err();
        assert!(
            matches!(&err, ActorError::InternalError(detail) if detail == "remote connection lost"),
            "{phase}: {err:?}"
        );
        if !killed {
            assert_eq!(case.text("ledger.log"), "entered 7\n");
            std::fs::write(case.path("release"), b"").unwrap();
        }
        serde_json::json!({"error": err.to_string()})
    };
    assert!(client.callbacks.is_empty());
    client.shutdown().await.unwrap();
    let exit = tokio::time::timeout(Duration::from_secs(45), receiver.wait())
        .await
        .unwrap()
        .unwrap();
    if killed {
        assert_eq!(exit.signal(), Some(libc::SIGKILL));
    } else {
        assert!(exit.success(), "{}", case.text("stderr.log"));
    }
    let report = exporter.shutdown(Duration::from_secs(5)).await.unwrap();
    assert_eq!(report.end, TraceExportEnd::Complete);
    assert_eq!(report.status.accepted_spans, 1);
    let caller = outgoing.service_spans(&case, "caller-otlp.json", "exit-caller");
    let handler = incoming.service_spans(&case, "receiver-otlp.json", "exit-receiver");
    assert_eq!(caller.len(), 1);
    assert_eq!(
        attribute(&caller[0], "parrot.span.status"),
        if phase == "reply" { "ok" } else { "error" }
    );
    assert_eq!(
        case.text("ledger.log"),
        if phase == "kill-before" {
            "entered 7\n"
        } else {
            "entered 7\ncommitted 7\n"
        }
    );
    assert_eq!(case.path("receiver.json").exists(), !killed);
    if killed {
        assert!(handler.is_empty());
    } else {
        assert_eq!(handler.len(), 1);
        assert_eq!(handler[0]["status"]["code"], 1);
        assert_eq!(caller[0]["traceId"], handler[0]["traceId"]);
        assert_eq!(caller[0]["spanId"], handler[0]["parentSpanId"]);
    }
    std::fs::write(
        case.path("caller.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "phase":phase, "outcome":outcome, "exit_code":exit.code(), "signal":exit.signal(),
            "pending_callbacks":client.callbacks.len()
        }))
        .unwrap(),
    )
    .unwrap();
}
