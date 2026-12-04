// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::trace::{SpanGuard, SpanKind, SpanStatus};
use parrot_app::debug::{TraceExportConfig, TraceExportEnd, TraceExporter};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnected_caller_and_finishing_receiver_keep_distinct_outcomes() {
    let case = Case::new("");
    let outgoing = Collector::new(200).await;
    let incoming = Collector::new(200).await;
    let python = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../interop/python");
    let mut receiver = tokio::process::Command::new("python3")
        .arg(python.join("tests/support/cancelled_ask_receiver.py"))
        .arg(case.dir.path())
        .arg(&incoming.url)
        .env("PYTHONPATH", python)
        .env("PARROT_NODE_ID", "cancel-receiver")
        .stderr(std::fs::File::create(case.path("stderr.log")).unwrap())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let client = client_at("cancel-receiver", &case.ready(&mut receiver).await).await;
    let actor = client
        .remote_ref("parrot://cancel-receiver/user/counter")
        .unwrap();
    let mut config = TraceExportConfig::new(&outgoing.url, "cancel-caller");
    config.allow_insecure_http = true;
    let mut exporter = TraceExporter::start(config).unwrap();
    let root = exporter.root();
    let request = tokio::spawn(async move {
        root.scope(async {
            let guard = SpanGuard::current(SpanKind::Application, "/caller/ask");
            let reply = actor.send(Box::new(counter::Count(7))).await;
            guard.finish(if reply.is_ok() {
                SpanStatus::Ok
            } else {
                SpanStatus::Error
            });
        })
        .await
    });
    tokio::time::timeout(Duration::from_secs(8), async {
        while case.text("ledger.log") != "entered 7\n" {
            assert!(
                !request.is_finished(),
                "request returned before the receiver gate"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("receiver admission");
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    client.shutdown().await.unwrap();
    assert!(
        case.wait(&mut receiver).await,
        "{}",
        case.text("stderr.log")
    );
    let report = exporter.shutdown(Duration::from_secs(5)).await.unwrap();
    assert_eq!(report.end, TraceExportEnd::Complete);
    assert_eq!(report.status.accepted_spans, 1);
    assert_eq!(case.text("ledger.log"), "entered 7\ncommitted 7\n");
    let caller = outgoing.service_spans(&case, "caller-otlp.json", "cancel-caller");
    let handler = incoming.service_spans(&case, "receiver-otlp.json", "cancel-receiver");
    assert_eq!((caller.len(), handler.len()), (1, 1));
    assert_eq!(attribute(&caller[0], "parrot.span.status"), "cancelled");
    assert_eq!(handler[0]["status"]["code"], 1);
    assert_eq!(caller[0]["traceId"], handler[0]["traceId"]);
    assert_eq!(caller[0]["spanId"], handler[0]["parentSpanId"]);
}
