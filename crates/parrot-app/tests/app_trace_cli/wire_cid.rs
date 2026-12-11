// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_app::debug::Recording;
use parrot_remote::frame::frame_type;
use serde_json::Value;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cid_query_joins_live_handlers_to_recorded_tcp_requests_and_otlp_clocks() {
    let case = Case::new("");
    let collector = Collector::new(200).await;
    let socket = case.path("query.sock");
    let capture = case.path("receiver.jsonl");
    let mut host = case.start(&[
        "--record",
        capture.to_str().unwrap(),
        "--trace-otlp",
        &collector.url,
        "--trace-allow-http",
        "--trace-socket",
        socket.to_str().unwrap(),
    ]);
    let endpoint = case.ready(&mut host).await;
    let mut requests = Vec::new();
    let mut total = 0;
    for name in ["left", "right"] {
        let capture = case.path(&format!("{name}.jsonl"));
        let recording = Recording::start(&capture, Default::default(), Default::default()).unwrap();
        let config = RemoteConfig::tcp(name, None).with_capture(recording.capture());
        let client = RemoteActorSystem::new(config, Arc::new(Empty)).unwrap();
        client.start().await.unwrap();
        client
            .connect(&NodeAddr::tcp("app-host", endpoint.trim().parse().unwrap()))
            .await
            .unwrap();
        let actor = client.remote_ref("parrot://app-host/user/counter").unwrap();
        let mut roots = Vec::new();
        for amount in [2, 7] {
            let root = TraceContext::root();
            let result = root
                .in_scope(|| actor.send(Box::new(counter::Count(amount))))
                .await
                .unwrap();
            total += amount;
            assert_eq!(result.downcast::<counter::Count>().unwrap().0, total);
            roots.push(root);
        }
        client.shutdown().await.unwrap();
        recording.finish().unwrap();
        let cids: Vec<_> = std::fs::read_to_string(capture)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str::<Value>(s).unwrap())
            .filter(|row| {
                row["frame"]["dir"] == "tx" && row["frame"]["frame_type"] == frame_type::ASK
            })
            .map(|row| row["frame"]["cid"].as_u64().unwrap())
            .collect();
        assert_eq!(cids.len(), 2);
        assert_ne!(cids[0], cids[1]);
        requests.extend(cids.into_iter().zip(roots));
    }
    let first = requests[0].0;
    assert_eq!(
        first, requests[2].0,
        "independent clients must exercise CID reuse"
    );
    assert_eq!(requests[1].0, requests[3].0);
    for cid in [first, requests[1].0, u64::MAX] {
        let file = format!("cid-{cid}.log");
        let mut query = case.trace(
            &[
                "trace-case",
                "--socket",
                socket.to_str().unwrap(),
                "--cid",
                &cid.to_string(),
            ],
            &file,
        );
        assert!(
            case.wait(&mut query).await,
            "{}",
            case.text(&format!("{file}.stderr"))
        );
        let output = case.text(&file);
        let selected = requests.iter().filter(|(id, _)| *id == cid).count();
        assert!(output.contains(&format!("wire_cid={cid}\n")));
        assert!(
            output.contains(&format!("records={selected} emitted={selected} omitted=0 ")),
            "{output}"
        );
        assert!(!output.contains("/application/startup"));
        for (id, root) in &requests {
            assert_eq!(
                output.contains(&format!("trace={}", hex(&root.trace_id()))),
                *id == cid
            );
        }
    }
    case.signal(&host);
    assert!(case.wait(&mut host).await, "{}", case.text("stderr.log"));
    assert_eq!(case.receipt()["complete"], true);
    let spans = collector.spans(&case);
    assert_eq!(spans.len(), 8);
    for (cid, root) in &requests {
        let text = case.text(&format!("cid-{cid}.log"));
        let line = text
            .lines()
            .find(|s| s.contains(&format!("trace={}", hex(&root.trace_id()))))
            .unwrap();
        let number = |s: &str, prefix: &str| {
            s.split_whitespace()
                .find_map(|word| word.strip_prefix(prefix))
                .unwrap()
                .parse::<u64>()
                .unwrap()
        };
        let origin = number(&text, "origin_unix_ns=");
        let start = origin + number(line, "start_ns=");
        let span = spans
            .iter()
            .find(|s| s["traceId"] == hex(&root.trace_id()))
            .unwrap();
        assert!(line.contains(&format!("span={}", span["spanId"].as_str().unwrap())));
        assert_eq!(span["parentSpanId"], hex(&root.span_id()));
        assert_eq!(span["startTimeUnixNano"], start.to_string());
        assert_eq!(
            span["endTimeUnixNano"],
            (start + number(line, "duration_ns=")).to_string()
        );
    }
    replay_recorded_replies(&case, &capture).await;
}

async fn replay_recorded_replies(original: &Case, capture: &Path) {
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;

    let mut received = HashMap::new();
    let mut expected = Vec::new();
    for line in std::fs::read_to_string(capture).unwrap().lines() {
        let row: Value = serde_json::from_str(line).unwrap();
        let Some(frame) = row.get("frame") else {
            continue;
        };
        let key = (
            frame["wire"]["connection"].as_u64().unwrap(),
            frame["cid"].as_u64().unwrap(),
        );
        if frame["dir"] == "rx" && frame["frame_type"] == frame_type::ASK {
            assert!(received.insert(key, frame["seq"].clone()).is_none());
        }
        if frame["dir"] == "tx"
            && frame["frame_type"] == frame_type::REPLY
            && frame["type_key"] == "bin:example.ReplayCount#v1"
        {
            expected.push(serde_json::json!({
                "seq": received.remove(&key).unwrap(), "cid": key.1, "batch_index": null,
                "type_key": frame["type_key"], "payload_hex": frame["payload_hex"]
            }));
        }
    }
    assert!(received.is_empty());
    assert_eq!(expected.len(), 4);
    let digest = Sha256::digest(serde_json::to_vec(&expected).unwrap());
    let mut previous_trace = None;
    for pass in 1..=2 {
        let fresh = Case::new("");
        let collector = Collector::new(200).await;
        let report_path = original.path(&format!("replay-{pass}.json"));
        let mut replay = fresh.start_command(
            "replay",
            &[
                "--input",
                capture.to_str().unwrap(),
                "--target-node",
                "app-host",
                "--report",
                report_path.to_str().unwrap(),
                "--trace-otlp",
                &collector.url,
                "--trace-allow-http",
            ],
        );
        assert!(
            fresh.wait(&mut replay).await,
            "{}",
            fresh.text("stderr.log")
        );
        let report: Value = serde_json::from_slice(&std::fs::read(report_path).unwrap()).unwrap();
        assert_eq!(report["status"], "succeeded");
        assert_eq!(report["delivered"], 4);
        assert_eq!(report["replies"], serde_json::json!(expected));
        assert_eq!(
            Sha256::digest(serde_json::to_vec(&report["replies"]).unwrap()),
            digest
        );
        assert_eq!(fresh.text("actor.log"), original.text("actor.log"));
        assert_eq!(fresh.receipt()["complete"], true);
        let mut spans =
            collector.service_spans(original, &format!("replay-{pass}-otlp.json"), "trace-case");
        // Publication schedules initialization. Replay can start while init is still running.
        // Normalize across phases by causal role, retaining actual sequence within each role.
        spans.sort_by_key(|s| {
            let phase = match (
                attribute(s, "parrot.span.kind"),
                s["name"].as_str().unwrap(),
            ) {
                ("application", "/application/startup") => 0,
                ("actor_init", "/user/counter") => 1,
                ("application", "/application/replay") => 2,
                ("dynamic_handler", "/user/counter") => 3,
                ("application", "/application/teardown") => 4,
                ("actor_before_stop", "/user/counter") => 5,
                unexpected => panic!("unexpected replay event {unexpected:?}"),
            };
            (
                phase,
                attribute(s, "parrot.span.sequence").parse::<u64>().unwrap(),
            )
        });
        let trace = replay_trace(&spans, &expected);
        let bytes = serde_json::to_vec(&trace).unwrap();
        std::fs::write(original.path(&format!("replay-{pass}-trace.json")), &bytes).unwrap();
        let trace_hash = format!("{:x}", Sha256::digest(&bytes));
        if let Some(first) = previous_trace.replace(trace_hash.clone()) {
            assert_eq!(
                first, trace_hash,
                "fresh instances produced different causal traces"
            );
        }
        std::fs::write(
            original.path(&format!("replay-{pass}-trace.sha256")),
            format!("{trace_hash}\n"),
        )
        .unwrap();
    }
    std::fs::write(original.path("reply-sha256.txt"), format!("{digest:x}\n")).unwrap();
}

fn replay_trace(spans: &[Value], replies: &[Value]) -> Vec<Value> {
    let nanos = |s: &Value, key: &str| s[key].as_str().unwrap().parse::<u64>().unwrap();
    let first_handler = spans
        .iter()
        .find(|s| attribute(s, "parrot.span.kind") == "dynamic_handler")
        .unwrap();
    for role in ["actor_init", "actor_before_stop"] {
        assert_eq!(
            spans
                .iter()
                .filter(|s| attribute(s, "parrot.span.kind") == role)
                .count(),
            1
        );
    }
    for root in [
        "/application/startup",
        "/application/replay",
        "/application/teardown",
    ] {
        assert_eq!(
            spans
                .iter()
                .filter(|s| s["name"] == root && s.get("parentSpanId").is_none())
                .count(),
            1
        );
    }
    let mut handlers = 0;
    let mut events = Vec::new();
    for (index, span) in spans.iter().enumerate() {
        assert_eq!(span["status"]["code"], 1);
        let kind = attribute(span, "parrot.span.kind");
        let parent = span.get("parentSpanId").map(|id| {
            let matches: Vec<_> = spans
                .iter()
                .enumerate()
                .filter(|(_, p)| p["spanId"] == *id && p["traceId"] == span["traceId"])
                .collect();
            assert_eq!(
                matches.len(),
                1,
                "every recorded child must have exactly one parent"
            );
            matches[0].0
        });
        let mut event = serde_json::json!({"kind":kind, "target":span["name"], "status":span["status"]["code"], "parent":parent});
        if kind == "dynamic_handler" {
            assert_eq!(span["name"], "/user/counter");
            assert_eq!(spans[parent.unwrap()]["name"], "/application/replay");
            event["reply"] = replies[handlers].clone();
            handlers += 1;
        }
        if let Some(parent) = parent {
            assert_ne!(index, parent);
            assert!(nanos(&spans[parent], "startTimeUnixNano") <= nanos(span, "startTimeUnixNano"));
            if kind == "actor_init" {
                assert_eq!(spans[parent]["name"], "/application/startup");
                assert!(
                    nanos(span, "endTimeUnixNano") <= nanos(first_handler, "startTimeUnixNano")
                );
            } else {
                if kind == "actor_before_stop" {
                    assert_eq!(spans[parent]["name"], "/application/teardown");
                }
                assert!(nanos(span, "endTimeUnixNano") <= nanos(&spans[parent], "endTimeUnixNano"));
            }
        } else {
            assert_eq!(kind, "application");
        }
        events.push(event);
    }
    assert_eq!(handlers, replies.len());
    events
}
