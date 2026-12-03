// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::trace::TraceParent;
use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn negotiated_python_forward_preserves_sampled_and_unrecorded_parents() {
    for (relay_rate, leaf_rate) in [(500_000, 500_000), (0, 1_000_000)] {
        exercise(relay_rate, leaf_rate).await;
    }
}

async fn exercise(relay_rate: u32, leaf_rate: u32) {
    let case = Case::new("");
    let leaf_sink = Collector::new(200).await;
    let relay_sink = Collector::new(200).await;
    let mut manifest = case.text("app.toml");
    manifest.push_str(&format!(
        "\n[config_overlay.tracing]\notlp_endpoint = '{}'\nallow_insecure_http = true\nsample_per_million = {leaf_rate}\n",
        leaf_sink.url
    ));
    std::fs::write(case.path("app.toml"), manifest).unwrap();
    let mut leaf = case.start(&[]);
    let address: std::net::SocketAddr = case.ready(&mut leaf).await.trim().parse().unwrap();
    let python = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../interop/python");
    let mut relay = tokio::process::Command::new("python3")
        .arg(python.join("tests/support/sampling_relay.py"))
        .arg(case.dir.path())
        .arg(address.port().to_string())
        .arg(&relay_sink.url)
        .arg(relay_rate.to_string())
        .env("PYTHONPATH", &python)
        .env("PARROT_NODE_ID", "python-relay")
        .stderr(std::fs::File::create(case.path("relay.log")).unwrap())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let endpoint = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let value = case.text("relay-ready");
            if !value.is_empty() {
                break value;
            }
            assert!(
                relay.try_wait().unwrap().is_none(),
                "{}",
                case.text("relay.log")
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Python relay startup deadline");
    let client = client_at("python-relay", &endpoint).await;
    let actor = client
        .remote_ref("parrot://python-relay/ray/user/dispatcher")
        .unwrap();
    let mut requests = Vec::new();
    let suffixes = [0u64, (1 << 55) - 1, 1 << 55, (1 << 56) - 1, (1 << 56) - 2];
    for (i, low) in suffixes.into_iter().enumerate() {
        let mut id = [0xf1; 16];
        id[9..].copy_from_slice(&low.to_be_bytes()[1..]);
        let parent_id = [10 + i as u8; 8];
        let parent = TraceContext::remote_parent(TraceParent::new(id, parent_id).unwrap());
        let increment = if i == 4 { -1 } else { 7 };
        let response = parent
            .in_scope(|| {
                actor.send_with_timeout(
                    Box::new(counter::Count(increment)),
                    Some(Duration::from_secs(10)),
                )
            })
            .await;
        let reply = if increment < 0 {
            assert!(response.is_err());
            json!("error")
        } else {
            let count = response.unwrap().downcast::<counter::Count>().unwrap().0;
            assert_eq!(count, 7 * (i as i64 + 1));
            json!(count)
        };
        requests.push(json!({"trace":hex(&id),"parent":hex(&parent_id),"reply":reply}));
    }
    std::fs::write(
        case.path("requests.json"),
        serde_json::to_vec_pretty(&requests).unwrap(),
    )
    .unwrap();
    client.shutdown().await.unwrap();
    assert!(case.wait(&mut relay).await, "{}", case.text("relay.log"));
    case.signal(&leaf);
    assert!(case.wait(&mut leaf).await, "{}", case.text("stderr.log"));
    let middle = relay_sink.service_spans(&case, "relay-otlp.json", "sampling-relay");
    let leaf_spans = leaf_sink.spans(&case);
    let handlers: Vec<_> = leaf_spans
        .iter()
        .filter(|s| attribute(s, "parrot.span.kind") == "dynamic_handler")
        .collect();
    assert_eq!(middle.len(), if relay_rate == 0 { 0 } else { 3 });
    assert_eq!(handlers.len(), if leaf_rate == 1_000_000 { 5 } else { 3 });
    for (i, request) in requests.iter().enumerate() {
        let forwarded = middle.iter().find(|s| s["traceId"] == request["trace"]);
        let terminal = handlers.iter().find(|s| s["traceId"] == request["trace"]);
        assert_eq!(forwarded.is_some(), relay_rate != 0 && i >= 2);
        assert_eq!(terminal.is_some(), leaf_rate == 1_000_000 || i >= 2);
        let expected_parent = if let Some(span) = forwarded {
            assert_eq!(span["parentSpanId"], request["parent"]);
            assert_ne!(span["spanId"], request["parent"]);
            assert_eq!(span["status"]["code"], if i == 4 { 2 } else { 1 });
            &span["spanId"]
        } else {
            &request["parent"]
        };
        if let Some(span) = terminal {
            assert_eq!(&span["parentSpanId"], expected_parent);
            assert_ne!(&span["spanId"], expected_parent);
            assert_eq!(span["status"]["code"], if i == 4 { 2 } else { 1 });
        }
    }
    let journal = case.text("actor.log");
    let retirement = journal
        .strip_prefix(concat!(
            "started\nhandling 7\nvalue 7\nhandling 7\nvalue 14\n",
            "handling 7\nvalue 21\nhandling 7\nvalue 28\nhandling -1\n"
        ))
        .expect("counter must process every forwarded request exactly once");
    // A failed actor can be disposed before the normal pre-stop hook.
    assert!(matches!(retirement, "disposed\n" | "stopped\ndisposed\n"));
    let receipt: Value = serde_json::from_str(&case.text("relay-receipt.json")).unwrap();
    assert_eq!(receipt["ok"], true);
    assert_eq!(receipt["dropped"], 0);
    assert_eq!(receipt["exported"], middle.len());
    assert_eq!(receipt["sampled_out"], requests.len() - middle.len());
    let receipt = case.receipt();
    assert_eq!(receipt["complete"], true);
    assert_eq!(receipt["overwritten"], 0);
    assert_eq!(receipt["accepted_spans"], leaf_spans.len());
    assert_eq!(
        receipt["sampled_out"].as_u64().unwrap() + leaf_spans.len() as u64,
        7
    );
}
