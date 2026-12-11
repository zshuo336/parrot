// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::{
    actor::{Actor, ActorState, EmptyConfig},
    errors::ActorError,
    types::{ActorResult, BoxedFuture, BoxedMessage},
};
use serde_json::json;
use std::io::Write;

struct Ledger {
    journal: std::fs::File,
    release: PathBuf,
    fail: bool,
}

impl Drop for Ledger {
    fn drop(&mut self) {
        writeln!(self.journal, "disposed").unwrap();
    }
}

impl Actor for Ledger {
    type Config = EmptyConfig;
    type Context = parrot::thread::context::ThreadContext<Self>;
    fn state(&self) -> ActorState {
        ActorState::Running
    }

    fn receive_message<'a>(
        &'a mut self,
        msg: BoxedMessage,
        _: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            let value = msg.downcast_ref::<counter::Count>().unwrap().0;
            writeln!(self.journal, "entered {value}").unwrap();
            tokio::time::timeout(Duration::from_secs(15), async {
                while !self.release.is_file() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("parent failed to release handler");
            if self.fail {
                writeln!(self.journal, "rejected {value}").unwrap();
                return Err(ActorError::MessageHandlingError(
                    "ledger rejected input".into(),
                ));
            }
            writeln!(self.journal, "committed {value}").unwrap();
            Ok(msg)
        })
    }
    fn before_stop<'a>(&'a mut self, _: &'a mut Self::Context) -> BoxedFuture<'a, ActorResult<()>> {
        Box::pin(async move {
            writeln!(self.journal, "stopped").unwrap();
            Ok(())
        })
    }
}

fn spawn(
    engine: Arc<parrot::thread::ThreadActorSystem>,
    path: String,
    cfg: Option<toml::Table>,
) -> BoxedFuture<'static, ActorResult<BoxedActorRef>> {
    Box::pin(async move {
        let cfg = cfg.unwrap();
        let ledger = Ledger {
            journal: std::fs::File::create(cfg["journal"].as_str().unwrap()).unwrap(),
            release: cfg["release"].as_str().unwrap().into(),
            fail: cfg["fail"].as_bool().unwrap(),
        };
        let actor = engine
            .spawn_at(ledger, &path, None, Default::default())
            .await
            .map_err(|e| ActorError::InitializationError(e.to_string()))?;
        Ok(Box::new(actor) as BoxedActorRef)
    })
}
parrot_api::message::inventory::submit! {
    parrot_app::host::ThreadPropsFactory { name: "test.mirror-business-ledger", spawn }
}

async fn wait_for_entry(case: &Case, role: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !case.text(&format!("{role}.log")).contains("entered 17\n") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{role} did not enter: {}", case.text("stderr.log")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_mirror_outcomes_match_primary_shadow_and_trace_receipts() {
    for mode in [
        "plain",
        "blocked-shadow",
        "shadow-error",
        "primary-error",
        "disconnected",
        "retiring-shadow",
    ] {
        exercise(mode).await;
    }
}

async fn query_cid(case: &Case, socket: &Path, log: &str) -> String {
    let mut child = case.trace(
        &[
            "trace-case",
            "--socket",
            socket.to_str().unwrap(),
            "--cid",
            "1",
        ],
        log,
    );
    assert!(
        case.wait(&mut child).await,
        "{}",
        case.text(&format!("{log}.stderr"))
    );
    case.text(log)
}

fn started(query: &str) -> u64 {
    query
        .split_whitespace()
        .find_map(|field| field.strip_prefix("started="))
        .unwrap()
        .parse()
        .unwrap()
}

async fn exercise(mode: &str) {
    let case = Case::new("");
    let sink = Collector::new(200).await;
    let socket = case.path("trace.sock");
    let mut manifest = String::from("name='trace-case'\nversion='1.0.0'\n");
    if mode != "plain" {
        manifest.push_str(
            "[[mirrors]]\nsource='primary'\nshadow='shadow'\ndelivery_timeout_ms=10000\n",
        );
    }
    for role in ["primary", "shadow"] {
        let fail = mode == format!("{role}-error");
        manifest.push_str(&format!(
            "[[components]]\nname='{role}'\nengine='parrot'\nartifact={{Props={{factory='test.mirror-business-ledger'}}}}\n[components.config]\njournal='{}'\nrelease='{}'\nfail={fail}\n",
            case.path(&format!("{role}.log")).display(), case.path(&format!("release-{role}")).display()
        ));
    }
    manifest.push_str("[config_overlay.remote.node]\nbind='127.0.0.1:0'\n[config_overlay.thread]\nshared_pool_size=2\nshared_burst_workers_max=0\n");
    std::fs::write(case.path("app.toml"), manifest).unwrap();
    let capture = case.path("frames.jsonl");
    let mut host = case.start(&[
        "--trace-otlp",
        &sink.url,
        "--trace-allow-http",
        "--trace-socket",
        socket.to_str().unwrap(),
        "--record",
        capture.to_str().unwrap(),
    ]);
    let client = client(&case.ready(&mut host).await).await;
    let actor = client.remote_ref("parrot://app-host/user/primary").unwrap();
    let parent = TraceContext::root();
    let trace = hex(&parent.trace_id());
    let parent_id = hex(&parent.span_id());
    let call = tokio::spawn(async move {
        parent
            .in_scope(|| actor.send(Box::new(counter::Count(17))))
            .await
    });
    wait_for_entry(&case, "primary").await;
    if mode != "plain" {
        wait_for_entry(&case, "shadow").await;
    }
    let reply = if mode == "disconnected" {
        call.abort();
        assert!(call.await.is_err_and(|e| e.is_cancelled()));
        client.shutdown().await.unwrap();
        std::fs::write(case.path("release-primary"), []).unwrap();
        json!("caller cancelled")
    } else {
        std::fs::write(case.path("release-primary"), []).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(4), call)
            .await
            .expect("primary reply waited for shadow release")
            .unwrap();
        if mode == "primary-error" {
            assert!(outcome.is_err());
            json!("handler error")
        } else {
            assert_eq!(outcome.unwrap().downcast::<counter::Count>().unwrap().0, 17);
            json!(17)
        }
    };
    if mode != "plain" {
        assert_eq!(case.text("shadow.log"), "entered 17\n");
    }
    let retiring = mode == "retiring-shadow";
    if !retiring {
        std::fs::write(case.path("release-shadow"), []).unwrap();
    }
    let count = if mode == "plain" || retiring { 1 } else { 2 };
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let spans = sink.spans(&case);
            if spans
                .iter()
                .filter(|s| {
                    s["traceId"] == trace && attribute(s, "parrot.span.kind") == "dynamic_handler"
                })
                .count()
                == count
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "{mode}: {} {}",
            case.text("documents.json"),
            case.text("stderr.log")
        )
    });
    let query = query_cid(&case, &socket, "query.log").await;
    if mode != "disconnected" {
        client.shutdown().await.unwrap();
    }
    case.signal(&host);
    if retiring {
        let before_signal = started(&query);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let draining = query_cid(&case, &socket, "draining.log").await;
                if started(&draining) > before_signal {
                    assert!(draining.contains("records=1 emitted=1 omitted=0"));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("teardown must start while the shadow is blocked");
        assert_eq!(case.text("shadow.log"), "entered 17\n");
        std::fs::write(case.path("release-shadow"), []).unwrap();
    }
    let host_ok = case.wait(&mut host).await;
    let spans = sink.spans(&case);
    let receipt = case.receipt();
    assert_eq!(receipt["complete"], true);
    assert_eq!(receipt["accepted_spans"], spans.len());
    assert_eq!(receipt["in_flight"], 0);
    assert!(query.contains(&format!("records={count} emitted={count} omitted=0")));
    for role in ["primary", "shadow"] {
        let journal = case.text(&format!("{role}.log"));
        assert!(journal.ends_with("disposed\n"), "{mode}/{role}: {journal}");
        let handlers: Vec<_> = spans
            .iter()
            .filter(|s| {
                s["traceId"] == trace
                    && s["name"] == format!("/user/{role}")
                    && attribute(s, "parrot.span.kind") == "dynamic_handler"
            })
            .collect();
        if role == "shadow" && mode == "plain" {
            assert!(handlers.is_empty());
            assert!(!journal.contains("entered"));
            continue;
        }
        assert_eq!(handlers.len(), 1, "{mode}/{role}");
        let handler = handlers[0];
        assert_eq!(handler["parentSpanId"], parent_id);
        assert_eq!(handler["traceId"], trace);
        assert_eq!(
            query.contains(&format!("span={}", handler["spanId"].as_str().unwrap())),
            !(retiring && role == "shadow")
        );
        let failed = mode == format!("{role}-error");
        assert_eq!(handler["status"]["code"], if failed { 2 } else { 1 });
        let events: Vec<_> = journal
            .lines()
            .filter(|s| *s != "stopped" && *s != "disposed")
            .collect();
        assert_eq!(
            events,
            [
                "entered 17",
                if failed {
                    "rejected 17"
                } else {
                    "committed 17"
                }
            ]
        );
    }
    assert!(host_ok, "{mode}: {}", case.text("stderr.log"));
    if retiring {
        assert_eq!(
            case.text("shadow.log"),
            "entered 17\ncommitted 17\nstopped\ndisposed\n"
        );
        let teardown = spans
            .iter()
            .find(|s| s["name"] == "/application/teardown")
            .unwrap();
        let business = spans
            .iter()
            .find(|s| s["traceId"] == trace && s["name"] == "/user/shadow")
            .unwrap();
        let stop = spans
            .iter()
            .find(|s| {
                s["name"] == "/user/shadow"
                    && attribute(s, "parrot.span.kind") == "actor_before_stop"
            })
            .unwrap();
        assert_eq!(stop["traceId"], teardown["traceId"]);
        assert_eq!(stop["parentSpanId"], teardown["spanId"]);
        let time =
            |s: &serde_json::Value, key: &str| s[key].as_str().unwrap().parse::<u64>().unwrap();
        assert!(time(business, "startTimeUnixNano") <= time(teardown, "startTimeUnixNano"));
        assert!(time(teardown, "startTimeUnixNano") <= time(business, "endTimeUnixNano"));
        assert!(time(business, "endTimeUnixNano") <= time(stop, "startTimeUnixNano"));
        assert!(time(stop, "endTimeUnixNano") <= time(teardown, "endTimeUnixNano"));
    }
    let wire = std::fs::read_to_string(capture).unwrap();
    let mut frames = wire
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap());
    let ask = frames
        .find(|r| r["frame"]["frame_type"] == parrot_remote::frame::frame_type::ASK)
        .unwrap();
    assert_eq!(ask["frame"]["cid"], 1);
    std::fs::write(
        case.path("outcome.json"),
        serde_json::to_vec_pretty(&json!({
            "mode": mode, "caller": reply, "trace":trace, "parent":parent_id, "host_ok":host_ok
        }))
        .unwrap(),
    )
    .unwrap();
}
