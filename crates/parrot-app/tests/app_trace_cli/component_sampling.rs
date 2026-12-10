// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::{address::ActorRefExt, message::Message, trace::TraceParent};
use parrot_app::manifest::ArtifactRef;
use serde_json::json;
use sha2::{Digest, Sha256};

#[cfg(feature = "dylib")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_guest_observes_handler_under_host_sampling() {
    use parrot_app::host::dylib::DylibAsk;
    let path = native_fixture::fixture();
    let digest = format!("{:x}", Sha256::digest(std::fs::read(path).unwrap()));
    let uri = url::Url::from_file_path(path).unwrap().to_string();
    exercise(
        ArtifactRef::Dylib {
            digest: digest.clone(),
            uri,
            abi: 1,
        },
        &["--trust-native-sha256", &digest],
        "trace-parent",
        |key, bytes| DylibAsk {
            type_key: key.into(),
            payload: bytes,
        },
        |reply| reply.0,
    )
    .await;
}

#[cfg(feature = "wasm")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wasm_guest_observes_handler_under_host_sampling() {
    use parrot_app::host::wasm::WasmAsk;
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../parrot-wasm/tests/fixtures/trace-component.wasm");
    let digest = format!("{:x}", Sha256::digest(std::fs::read(&path).unwrap()));
    let uri = url::Url::from_file_path(path).unwrap().to_string();
    exercise(
        ArtifactRef::Wasm { digest, uri },
        // Exercise trace propagation even when the host process is descheduled
        // during a guest call. The Wasm deadline suite covers preemption.
        &["--wasm-epoch-ticks", "1000"],
        "parent",
        |key, bytes| WasmAsk {
            type_key: key.into(),
            payload: bytes,
        },
        |reply| reply.0,
    )
    .await;
}

async fn exercise<M: Message>(
    artifact: ArtifactRef,
    flags: &[&str],
    identity_key: &str,
    request: impl Fn(&str, Vec<u8>) -> M,
    bytes: impl Fn(M::Result) -> Vec<u8>,
) {
    let (kind, lifecycle): (_, &[(&str, &str)]) = match &artifact {
        ArtifactRef::Dylib { .. } => (
            "native_lifecycle",
            &[
                ("native/load:/user/guest", "actor_init"),
                ("native/construct:/user/guest", "actor_init"),
                ("native/retire:/user/guest", "actor_before_stop"),
                ("native/drain:/user/guest", "native/retire:/user/guest"),
            ],
        ),
        ArtifactRef::Wasm { .. } => (
            "wasm_lifecycle",
            &[
                ("wasm/on-start:/user/guest", "actor_init"),
                ("wasm/on-drain:/user/guest", "actor_before_stop"),
            ],
        ),
        _ => unreachable!(),
    };
    for ppm in [1_000_000, 0] {
        let case = Case::new("");
        let collector = Collector::new(200).await;
        let mut manifest: toml::Table = toml::from_str(&case.text("app.toml")).unwrap();
        let component = manifest
            .get_mut("components")
            .unwrap()
            .as_array_mut()
            .unwrap()[0]
            .as_table_mut()
            .unwrap();
        component.insert("name".into(), "guest".into());
        component.insert("artifact".into(), toml::Value::try_from(&artifact).unwrap());
        component.remove("config");
        manifest
            .get_mut("config_overlay")
            .unwrap()
            .as_table_mut()
            .unwrap()
            .insert(
                "tracing".into(),
                toml::toml! { otlp_endpoint = (collector.url.clone())
                    allow_insecure_http = true
                    sample_per_million = ppm
                }
                .into(),
            );
        std::fs::write(case.path("app.toml"), toml::to_string(&manifest).unwrap()).unwrap();
        let mut host = case.start(flags);
        let client = client(&case.ready(&mut host).await).await;
        let guest = client.remote_ref("parrot://app-host/user/guest").unwrap();
        let trace_id = [0xc2; 16];
        let parent_id = [0x37; 8];
        let parent = TraceContext::remote_parent(TraceParent::new(trace_id, parent_id).unwrap());
        let payload = vec![0, 17, 255];
        let echo = bytes(
            parent
                .in_scope(|| guest.ask(request("echo", payload.clone())))
                .await
                .unwrap(),
        );
        assert_eq!(echo, payload);
        let observed = bytes(
            parent
                .in_scope(|| guest.ask(request(identity_key, vec![])))
                .await
                .unwrap(),
        );
        assert_eq!(observed.len(), 24);
        assert_eq!(observed[..16], trace_id);
        assert_ne!(observed[16..], parent_id);
        assert_ne!(observed[16..], [0; 8]);
        std::fs::write(
            case.path("guest.json"),
            serde_json::to_vec_pretty(&json!({
                "ppm": ppm, "echo": echo, "trace": hex(&trace_id), "caller": hex(&parent_id),
                "guest_handler": hex(&observed[16..])
            }))
            .unwrap(),
        )
        .unwrap();

        client.shutdown().await.unwrap();
        case.signal(&host);
        assert!(case.wait(&mut host).await, "{}", case.text("stderr.log"));
        let spans = collector.spans(&case);
        let receipt = case.receipt();
        assert_eq!(receipt["complete"], true);
        assert_eq!(receipt["in_flight"], 0);
        assert_eq!(receipt["pending_spans"], 0);
        assert_eq!(receipt["overwritten"], 0);
        assert_eq!(receipt["accepted_spans"], spans.len());
        if ppm == 0 {
            assert!(spans.is_empty());
            assert_eq!(receipt["sampled_out"], 6 + lifecycle.len());
        } else {
            assert_eq!(receipt["sampled_out"], 0);
            assert_eq!(spans.len(), 6 + lifecycle.len());
            let root = startup_span(&spans);
            let init = spans
                .iter()
                .find(|s| attribute(s, "parrot.span.kind") == "actor_init")
                .unwrap();
            assert_eq!(init["parentSpanId"], root["spanId"]);
            assert_eq!(init["traceId"], root["traceId"]);
            let teardown = spans
                .iter()
                .find(|s| s["name"] == "/application/teardown")
                .unwrap();
            assert!(teardown.get("parentSpanId").is_none());
            assert_ne!(teardown["traceId"], root["traceId"]);
            let stop = spans
                .iter()
                .find(|s| attribute(s, "parrot.span.kind") == "actor_before_stop")
                .unwrap();
            assert_eq!(stop["parentSpanId"], teardown["spanId"]);
            assert_eq!(stop["traceId"], teardown["traceId"]);
            for &(name, parent_name) in lifecycle {
                let child = spans.iter().find(|s| s["name"] == name).unwrap();
                let owner = match parent_name {
                    "actor_init" => init,
                    "actor_before_stop" => stop,
                    name => spans.iter().find(|s| s["name"] == name).unwrap(),
                };
                assert_eq!(attribute(child, "parrot.span.kind"), kind);
                assert_eq!(child["parentSpanId"], owner["spanId"]);
                assert_eq!(child["traceId"], owner["traceId"]);
            }
            assert!(spans.iter().all(|s| s["status"]["code"] == 1));
            let handlers: Vec<_> = spans
                .iter()
                .filter(|s| attribute(s, "parrot.span.kind") == "dynamic_handler")
                .collect();
            assert_eq!(handlers.len(), 2);
            for span in &handlers {
                assert_eq!(span["name"], "/user/guest");
                assert_eq!(span["traceId"], hex(&trace_id));
                assert_eq!(span["parentSpanId"], hex(&parent_id));
                assert_eq!(span["status"]["code"], 1);
            }
            assert_ne!(handlers[0]["spanId"], handlers[1]["spanId"]);
            assert_eq!(handlers[1]["spanId"], hex(&observed[16..]));
        }
    }
}
