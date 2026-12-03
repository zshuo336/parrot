// SPDX-License-Identifier: AGPL-3.0-only
use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recorded_business_reaches_remote_actor_and_both_collectors() {
    let original = Case::new("");
    let capture = original.path("frames.jsonl");
    let mut producer = original.start(&["--record", capture.to_str().unwrap()]);
    let sender = client(&original.ready(&mut producer).await).await;
    let counter = sender.remote_ref("parrot://app-host/user/counter").unwrap();
    counter
        .deliver_with_ack(Box::new(counter::Count(37)), Duration::from_secs(3))
        .await
        .unwrap();
    let reply = counter.send(Box::new(counter::Count(41))).await.unwrap();
    assert_eq!(reply.downcast::<counter::Count>().unwrap().0, 78);
    sender.shutdown().await.unwrap();
    original.signal(&producer);
    assert!(
        original.wait(&mut producer).await,
        "{}",
        original.text("stderr.log")
    );

    let storage = Case::new("");
    let replay = Case::new("");
    let upstream = Collector::new(200).await;
    let downstream = Collector::new(200).await;
    let mut server = storage.start(&["--trace-otlp", &downstream.url, "--trace-allow-http"]);
    let addr = storage.ready(&mut server).await;
    let mut manifest: toml::Value = replay.text("app.toml").parse().unwrap();
    let node = manifest["config_overlay"]["remote"]["node"]
        .as_table_mut()
        .unwrap();
    node.insert("node_id".into(), "replay-client".into());
    node.insert(
        "seeds".into(),
        toml::Value::Array(vec![format!("tcp://app-host@{addr}").into()]),
    );
    std::fs::write(replay.path("app.toml"), toml::to_string(&manifest).unwrap()).unwrap();
    let report_path = replay.path("report.json");
    let mut command = replay.start_command(
        "replay",
        &[
            "--input",
            capture.to_str().unwrap(),
            "--report",
            report_path.to_str().unwrap(),
            "--remote-node",
            "app-host",
            "--trace-otlp",
            &upstream.url,
            "--trace-allow-http",
        ],
    );
    assert!(
        replay.wait(&mut command).await,
        "{}",
        replay.text("stderr.log")
    );
    storage.signal(&server);
    assert!(
        storage.wait(&mut server).await,
        "{}",
        storage.text("stderr.log")
    );
    let report: serde_json::Value = serde_json::from_str(&replay.text("report.json")).unwrap();
    assert_eq!(report["delivered"], 2);
    assert_eq!(
        report["replies"][0]["type_key"],
        parrot_remote::frame::TELL_COMPLETION_KEY
    );
    assert_eq!(
        report["replies"][1]["type_key"],
        "bin:example.ReplayCount#v1"
    );
    assert_eq!(
        original.text("actor.log"),
        "started\nhandling 37\nvalue 37\nhandling 41\nvalue 78\nstopped\ndisposed\n"
    );
    assert_eq!(storage.text("actor.log"), original.text("actor.log"));
    assert!(!replay.path("actor.log").exists());
    assert_eq!(replay.receipt()["complete"], true);
    assert_eq!(storage.receipt()["complete"], true);
    let local = upstream.spans(&replay);
    let operations: Vec<_> = local
        .iter()
        .filter(|s| s["name"] == "/application/replay")
        .collect();
    assert_eq!(operations.len(), 1);
    let root = operations[0];
    assert_eq!(root["status"]["code"], 1);
    let remote = downstream.spans(&storage);
    let handlers: Vec<_> = remote
        .iter()
        .filter(|s| {
            s["name"] == "/user/counter" && attribute(s, "parrot.span.kind") == "dynamic_handler"
        })
        .collect();
    assert_eq!(handlers.len(), 2);
    assert_ne!(handlers[0]["spanId"], handlers[1]["spanId"]);
    for span in handlers {
        assert_eq!(span["traceId"], root["traceId"]);
        assert_eq!(span["parentSpanId"], root["spanId"]);
        assert_eq!(span["status"]["code"], 1);
    }
}
