// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_api::actor::{Actor, ActorState, EmptyConfig};
use parrot_api::errors::ActorError;
use parrot_api::types::{ActorResult, BoxedFuture, BoxedMessage};
use parrot_remote::frame::{flags, frame_type};
use sha2::{Digest, Sha256};
use std::io::Write;

struct Blob(Vec<u8>);
const KEY: &str = "bin:test.WireBlob#v1";
parrot_api::message::inventory::submit! {
    parrot_api::message::CodecRegistration {
        type_key: KEY, type_id: std::any::TypeId::of::<Blob>(),
        encode: |m| Ok(m.downcast_ref::<Blob>().ok_or("expected Blob")?.0.clone()),
        decode: |bytes| Ok(Box::new(Blob(bytes.to_vec())) as BoxedMessage),
    }
}
struct Ledger(std::fs::File);
impl Actor for Ledger {
    type Config = EmptyConfig;
    type Context = parrot::thread::context::ThreadContext<Self>;
    fn state(&self) -> ActorState {
        ActorState::Running
    }
    fn receive_message<'a>(
        &'a mut self,
        message: BoxedMessage,
        _: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            let blob = message
                .downcast_ref::<Blob>()
                .expect("registered binary payload");
            writeln!(self.0, "{:x}", Sha256::digest(&blob.0)).unwrap();
            Ok(message)
        })
    }
}
fn spawn(
    engine: Arc<parrot::thread::system::ThreadActorSystem>,
    path: String,
    config: Option<toml::Table>,
) -> BoxedFuture<'static, ActorResult<BoxedActorRef>> {
    Box::pin(async move {
        let file = std::fs::File::create(config.unwrap()["journal"].as_str().unwrap()).unwrap();
        let actor = engine
            .spawn_at(Ledger(file), &path, None, Default::default())
            .await
            .map_err(|e| ActorError::InternalError(e.to_string()))?;
        Ok(Box::new(actor) as BoxedActorRef)
    })
}
parrot_api::message::inventory::submit! {
    parrot_app::host::ThreadPropsFactory {name: "test.wire-ledger", spawn}
}

fn ledger_case(zstd: bool) -> Case {
    let case = Case::new("");
    let mut manifest = case
        .text("app.toml")
        .replace("example.replay-counter", "test.wire-ledger");
    if zstd {
        manifest.push_str("\n[config_overlay.remote.codec]\nextra_caps = 4\n");
    }
    std::fs::write(case.path("app.toml"), manifest).unwrap();
    case
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn negotiated_zstd_records_wire_bytes_and_replays_the_business_payload() {
    for enabled in [false, true] {
        check_capture(enabled, None).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protected_capture_replays_with_and_without_negotiated_zstd() {
    let mut key = tempfile::NamedTempFile::new().unwrap();
    key.write_all(&[0x42; 32]).unwrap();
    for enabled in [false, true] {
        check_capture(enabled, Some(key.path())).await;
    }
}

async fn check_capture(enabled: bool, key: Option<&Path>) {
    let original = ledger_case(enabled);
    let capture = original.path("frames.jsonl");
    let mut args = vec!["--record", capture.to_str().unwrap()];
    if let Some(path) = key {
        args.extend(["--wire-peer", "blob-client", path.to_str().unwrap()]);
    }
    let mut host = original.start(&args);
    let addr = original.ready(&mut host).await;
    let mut config = RemoteConfig::tcp("blob-client", None);
    config.wire_protection = key.map(|path| {
        parrot_remote::wire_protection::WirePair::from_file("app-host".into(), path).unwrap()
    });
    config.extra_caps = parrot_remote::handshake::caps::ZSTD;
    let sender = RemoteActorSystem::new(config, Arc::new(Empty)).unwrap();
    sender.start().await.unwrap();
    sender
        .connect(&NodeAddr::tcp("app-host", addr.trim().parse().unwrap()))
        .await
        .unwrap_or_else(|error| {
            panic!(
                "capture handshake (zstd={enabled}): {error}; host: {}",
                original.text("stderr.log")
            )
        });
    let actor = sender.remote_ref("parrot://app-host/user/counter").unwrap();
    let first = vec![1; 8192];
    let second: Vec<u8> = (0..8192).map(|i| (i % 61) as u8).collect();
    actor
        .deliver_with_ack(Box::new(Blob(first.clone())), Duration::from_secs(5))
        .await
        .unwrap();
    let parent = TraceContext::root();
    let reply = parent
        .in_scope(|| actor.send(Box::new(Blob(second.clone()))))
        .await
        .unwrap();
    assert_eq!(reply.downcast::<Blob>().unwrap().0, second);
    sender.shutdown().await.unwrap();
    original.signal(&host);
    assert!(
        original.wait(&mut host).await,
        "{}",
        original.text("stderr.log")
    );
    let mut kinds = Vec::new();
    for record in parrot_app::debug::ReplayLog::load_capture(&capture)
        .unwrap()
        .records
    {
        if record.type_key != KEY {
            continue;
        }
        let flags = record.wire.unwrap().flags;
        let payload = record.payload_hex;
        assert_eq!(flags & flags::COMPRESSED_ZSTD != 0, enabled);
        assert_eq!(flags & flags::APP_ENCRYPTED != 0, key.is_some());
        if enabled {
            assert!(payload.len() / 2 < 512);
            if key.is_none() {
                assert!(payload.starts_with("28b52ffd"));
            }
        } else {
            assert!(payload.len() / 2 >= 8192);
        }
        let kind = record.frame_type;
        if kind == frame_type::ASK {
            assert_ne!(flags & flags::TRACE_CONTEXT, 0);
        }
        kinds.push(kind);
    }
    assert_eq!(
        kinds,
        [frame_type::TELL, frame_type::ASK, frame_type::REPLY]
    );
    let replay = ledger_case(false);
    let report = replay.path("report.json");
    let mut replay_args = vec![
        "--input",
        capture.to_str().unwrap(),
        "--target-node",
        "app-host",
        "--report",
        report.to_str().unwrap(),
    ];
    if let Some(path) = key {
        replay_args.extend([
            "--protected-wire",
            "app-host",
            "blob-client",
            path.to_str().unwrap(),
        ]);
    }
    let mut child = replay.start_command("replay", &replay_args);
    assert!(
        replay.wait(&mut child).await,
        "{}",
        replay.text("stderr.log")
    );
    let report: serde_json::Value = serde_json::from_str(&replay.text("report.json")).unwrap();
    assert_eq!(report["delivered"], 2);
    assert_eq!(report["replies"][1]["payload_hex"], hex(&second));
    let expected = format!(
        "{:x}\n{:x}\n",
        Sha256::digest(first),
        Sha256::digest(second)
    );
    assert_eq!(original.text("actor.log"), expected);
    assert_eq!(replay.text("actor.log"), expected);
    if enabled {
        match key {
            None => assert_truncated_ask_prevents_replay(&original).await,
            Some(path) => assert_bad_reply_tag_prevents_replay(&original, path).await,
        }
    }
}

async fn assert_bad_reply_tag_prevents_replay(original: &Case, key: &Path) {
    let replay = ledger_case(false);
    let input = replay.path("damaged.jsonl");
    let mut file = std::fs::File::create(&input).unwrap();
    let mut seq = None;
    for line in original.text("frames.jsonl").lines() {
        let mut row: serde_json::Value = serde_json::from_str(line).unwrap();
        if row["frame"]["frame_type"].as_u64() == Some(u64::from(frame_type::REPLY))
            && row["frame"]["type_key"] == KEY
        {
            let frame = &mut row["frame"];
            assert!(seq.is_none());
            seq = frame["seq"].as_u64();
            let payload = frame["payload_hex"].as_str().unwrap();
            let last = if payload.ends_with('0') { "1" } else { "0" };
            frame["payload_hex"] = format!("{}{last}", &payload[..payload.len() - 1]).into();
        }
        writeln!(file, "{row}").unwrap();
    }
    drop(file);
    let seq = seq.expect("capture contains the business reply");
    let report = replay.path("report.json");
    let mut child = replay.start_command(
        "replay",
        &[
            "--input",
            input.to_str().unwrap(),
            "--target-node",
            "app-host",
            "--report",
            report.to_str().unwrap(),
            "--protected-wire",
            "app-host",
            "blob-client",
            key.to_str().unwrap(),
        ],
    );
    assert!(!replay.wait(&mut child).await);
    let stderr = replay.text("stderr.log");
    assert!(
        stderr.contains(&format!(
            "replay seq {seq}, 0 calls completed: protected Wire frame authentication failed"
        )),
        "{stderr}"
    );
    assert!(!report.exists());
    assert!(
        !replay.path("actor.log").exists(),
        "authentication must precede application startup"
    );
}

async fn assert_truncated_ask_prevents_replay(original: &Case) {
    let replay = ledger_case(false);
    let input = replay.path("truncated.jsonl");
    let mut file = std::fs::File::create(&input).unwrap();
    let mut damaged_seq = None;
    for line in original.text("frames.jsonl").lines() {
        let mut row: serde_json::Value = serde_json::from_str(line).unwrap();
        if row["frame"]["frame_type"].as_u64() == Some(u64::from(frame_type::ASK)) {
            let ask = &mut row["frame"];
            assert!(damaged_seq.is_none());
            damaged_seq = Some(ask["seq"].as_u64().unwrap());
            let payload = ask["payload_hex"].as_str().unwrap();
            ask["payload_hex"] = payload[..payload.len() - 2].into();
        }
        writeln!(file, "{row}").unwrap();
    }
    drop(file);
    let seq = damaged_seq.expect("capture contains a compressed ASK after a valid TELL");
    let report = replay.path("report.json");
    let mut child = replay.start_command(
        "replay",
        &[
            "--input",
            input.to_str().unwrap(),
            "--target-node",
            "app-host",
            "--report",
            report.to_str().unwrap(),
        ],
    );
    assert!(!replay.wait(&mut child).await);
    let result: serde_json::Value = serde_json::from_str(&replay.text("report.json")).unwrap();
    assert_eq!(result["failure_seq"], seq);
    assert_eq!(result["status"], "failed");
    assert_eq!(result["delivered"], 0);
    assert!(result["error"]
        .as_str()
        .unwrap()
        .contains("invalid or oversized zstd wire payload"));
    assert!(std::fs::read(replay.path("actor.log")).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_loss_preserves_live_business_and_rejects_the_entire_replay() {
    use parrot_app::debug::Recording;
    use parrot_remote::capture::CaptureLimits;

    let original = ledger_case(false);
    let capture = original.path("sender.jsonl");
    let limits = CaptureLimits {
        max_event_bytes: 2048,
        ..Default::default()
    };
    let recording = Recording::start(&capture, limits, Default::default()).unwrap();
    let mut host = original.start(&[]);
    let addr = original.ready(&mut host).await;
    let config = RemoteConfig::tcp("blob-client", None).with_capture(recording.capture());
    let sender = RemoteActorSystem::new(config, Arc::new(Empty)).unwrap();
    sender.start().await.unwrap();
    sender
        .connect(&NodeAddr::tcp("app-host", addr.trim().parse().unwrap()))
        .await
        .unwrap();
    let actor = sender.remote_ref("parrot://app-host/user/counter").unwrap();
    let first = vec![1; 32];
    let second = vec![2; 8192];
    actor
        .deliver_with_ack(Box::new(Blob(first.clone())), Duration::from_secs(5))
        .await
        .unwrap();
    let reply = actor.send(Box::new(Blob(second.clone()))).await.unwrap();
    assert_eq!(reply.downcast::<Blob>().unwrap().0, second);
    sender.shutdown().await.unwrap();
    original.signal(&host);
    assert!(original.wait(&mut host).await);
    assert_eq!(
        original.text("actor.log"),
        format!(
            "{:x}\n{:x}\n",
            Sha256::digest(first),
            Sha256::digest(second)
        )
    );
    let error = tokio::task::spawn_blocking(|| recording.finish())
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("lost frames"), "{error}");
    let rows: Vec<serde_json::Value> = original
        .text("sender.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let business: Vec<_> = rows
        .iter()
        .filter_map(|r| r.get("frame"))
        .filter(|f| f["type_key"] == KEY)
        .collect();
    assert_eq!(business.len(), 1);
    assert_eq!(business[0]["frame_type"], frame_type::TELL);
    let end = &rows.last().unwrap()["end"];
    assert_eq!(end["complete"], false);
    assert_eq!(end["stats"]["lost"], 2);
    assert_eq!(end["written"], end["stats"]["queued"]);
    assert_eq!(
        end["stats"]["observed"].as_u64(),
        Some(end["written"].as_u64().unwrap() + 2)
    );

    let replay = ledger_case(false);
    let report = replay.path("report.json");
    let mut child = replay.start_command(
        "replay",
        &[
            "--input",
            capture.to_str().unwrap(),
            "--direction",
            "tx",
            "--target-node",
            "app-host",
            "--report",
            report.to_str().unwrap(),
        ],
    );
    assert!(!replay.wait(&mut child).await);
    let stderr = replay.text("stderr.log");
    assert!(
        stderr.contains("missing frames, abandonment or inconsistent receipt"),
        "{stderr}"
    );
    assert!(!report.exists() && !replay.path("actor.log").exists());
}
