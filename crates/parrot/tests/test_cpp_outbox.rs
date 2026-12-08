// SPDX-License-Identifier: AGPL-3.0-only
#![cfg(unix)]

#[path = "support/cpp_inbox.rs"]
mod cpp_inbox;
#[path = "support/durable_counter.rs"]
mod durable_counter;
#[path = "support/lite_tls.rs"]
mod lite_tls;

use std::{fs, path::Path, time::Duration};
use tokio::process::{Child, Command};

async fn wait_for_file(child: &mut Child, file: &Path) {
    while !file.is_file() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "child exited before {}",
            file.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn compile_cpp(source: &str, binary: &Path) {
    let executable = std::env::current_exe().unwrap();
    let libraries = executable.parent().unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../interop/cpp-lite")
        .join(source);
    let mut compiler = Command::new(std::env::var_os("CXX").unwrap_or_else(|| "c++".into()));
    compiler
        .arg("-std=c++17")
        .arg(source)
        .arg("-L")
        .arg(libraries)
        .arg(format!("-Wl,-rpath,{}", libraries.display()))
        .arg("-lparrot_cpp_tls")
        .arg("-o")
        .arg(binary)
        .kill_on_drop(true);
    assert!(
        tokio::time::timeout(Duration::from_secs(60), compiler.status())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

fn cpp_program(binary: &Path) -> Command {
    // Cargo adds several target directories to the loader path. Prefer the
    // directory passed to the linker over a stale top-level cdylib.
    let loader = if cfg!(target_os = "macos") {
        "DYLD_LIBRARY_PATH"
    } else {
        "LD_LIBRARY_PATH"
    };
    let linked = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .to_owned();
    let mut paths = vec![linked];
    if let Some(existing) = std::env::var_os(loader) {
        paths.extend(std::env::split_paths(&existing));
    }
    let mut command = Command::new(binary);
    command.env(loader, std::env::join_paths(paths).unwrap());
    command
}

fn python_program(script: &str) -> Command {
    let package = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../interop/python");
    let mut command = Command::new("python3");
    command
        .env("PYTHONPATH", &package)
        .arg(package.join("tests").join(script))
        .arg(native_library());
    command
}

fn native_library() -> std::path::PathBuf {
    std::env::current_exe().unwrap().with_file_name(format!(
        "{}parrot_cpp_tls{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ))
}

fn jvm_program(main: &str) -> Command {
    let mut command = Command::new("java");
    command
        .arg("-cp")
        .arg(std::env::var_os("PARROT_JVM_CP").expect("JVM test classpath"))
        .arg(main)
        .arg(native_library());
    command
}

#[derive(Clone, Copy)]
enum Sender {
    Cpp,
    Python,
    Jvm,
    Erlang,
}

async fn compile_erlang(dir: &Path, sources: &[&str]) {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../interop/erlang");
    assert!(
        Command::new("erlc")
            .current_dir(source)
            .args(["-Werror", "-o"])
            .arg(dir)
            .args(sources)
            .kill_on_drop(true)
            .status()
            .await
            .unwrap()
            .success()
    );
}

fn erlang_program(dir: &Path, module: &str, helper: &str) -> Command {
    let exe = std::env::current_exe().unwrap();
    let port = exe.parent().unwrap().parent().unwrap().join(helper);
    let mut command = Command::new("erl");
    command
        .args(["-noshell", "-pa"])
        .arg(dir)
        .args(["-s", module, "run", "-extra"])
        .arg(port)
        .env("ERL_CRASH_DUMP", dir.join("crash.dump"));
    command
}

async fn kill_port(pid_file: &Path) {
    let pid: u32 = fs::read_to_string(pid_file).unwrap().parse().unwrap();
    assert!(pid > 1);
    assert!(
        Command::new("kill")
            .arg("-KILL")
            .arg(pid.to_string())
            .status()
            .await
            .unwrap()
            .success()
    );
}

#[tokio::test]
async fn cpp_outbox_payload_limits_survive_reopen_and_traced_retries() {
    use parrot_remote::{
        bytes::BytesMut,
        durable::{DURABLE_KEY, DurableEnvelope, Wal},
        frame::{Frame, MAX_FRAME_LEN},
    };
    use std::os::unix::ffi::OsStrExt;
    let directory = tempfile::tempdir().unwrap();
    let path = directory
        .path()
        .join(std::ffi::OsStr::from_bytes(b"limits-\xff"));
    fs::create_dir(&path).unwrap();
    let dir = path.as_path();
    let binary = dir.join("admission-client");
    compile_cpp("test_outbox_admission.cpp", &binary).await;
    let certs = lite_tls::tls_test_nodes(&[("reader.test", "reader.test")]);
    for (name, data) in [
        ("cert.pem", &certs[0].cert_pem),
        ("key.pem", &certs[0].key_pem),
        ("ca.pem", &certs[0].ca_pem),
    ] {
        fs::write(dir.join(name), data).unwrap();
    }
    let empty = DurableEnvelope {
        source: "reader.test".into(),
        session: "bounds".into(),
        receiver: "rust.test".into(),
        path: "/user/counter".into(),
        sequence: 1,
        type_key: "k".into(),
        payload: Default::default(),
    };
    let frame = Frame::tell_with_ack(
        1,
        &empty.target_path(),
        DURABLE_KEY,
        empty.encode().unwrap(),
    );
    let mut wire = BytesMut::new();
    frame.encode(&mut wire).unwrap();
    let exact = MAX_FRAME_LEN as usize + 4 - wire.len();
    // Hold the port without serving receipts. Both processes must recover pending records.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let peer = format!("tcp://rust.test@{}", listener.local_addr().unwrap());
    for phase in ["write", "reopen"] {
        let mut child = cpp_program(&binary);
        child
            .arg(dir)
            .arg(&peer)
            .arg(exact.to_string())
            .arg(phase)
            .kill_on_drop(true);
        let status = tokio::time::timeout(Duration::from_secs(120), child.status())
            .await
            .unwrap()
            .unwrap();
        assert!(
            status.success(),
            "C++ admission phase {phase} returned {status}"
        );
    }
    let records = Wal::open(dir.join("wal"))
        .unwrap()
        .replay("rust.test")
        .unwrap();
    assert_eq!(records.len(), 3);
    assert_eq!((records[0].seq, records[0].payload.len()), (1, 0));
    assert_eq!((records[1].seq, records[1].payload.len()), (2, exact));
    assert_eq!(records[1].payload[exact - 1], 0xa5);
    assert!(records[1].payload[..exact - 1].iter().all(|&b| b == 0x5a));
    assert_eq!((records[2].seq, records[2].payload.len()), (3, exact - 25));
    assert!(records[2].payload.iter().all(|&b| b == 0x5a));
}

#[tokio::test]
async fn cpp_outbox_replays_after_both_processes_exit() {
    outbox_recovery("cpp_outbox_replays_after_both_processes_exit", Sender::Cpp).await;
}

#[tokio::test]
async fn python_outbox_replays_after_both_processes_exit() {
    outbox_recovery(
        "python_outbox_replays_after_both_processes_exit",
        Sender::Python,
    )
    .await;
}

#[tokio::test]
#[ignore = "requires built JVM gateway; run make test-jvm-durable"]
async fn jvm_outbox_replays_after_both_processes_exit() {
    outbox_recovery("jvm_outbox_replays_after_both_processes_exit", Sender::Jvm).await;
}

#[tokio::test]
#[ignore = "requires OTP and built port executable; run make test-erl-durable"]
async fn erlang_outbox_replays_after_both_processes_exit() {
    outbox_recovery(
        "erlang_outbox_replays_after_both_processes_exit",
        Sender::Erlang,
    )
    .await;
}

async fn outbox_recovery(test_name: &str, sender: Sender) {
    const PEER: &str = "PARROT_CPP_OUTBOX_TEST_PEER";
    const CRASH: &str = "PARROT_CPP_OUTBOX_TEST_CRASH";
    if let Some(dir) = std::env::var_os(PEER) {
        durable_counter::peer(Path::new(&dir), std::env::var_os(CRASH).is_some()).await;
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    let executable = std::env::current_exe().unwrap();
    let binary = dir.join("client");
    fs::create_dir(dir.join("trace-receipts")).unwrap();
    if matches!(sender, Sender::Cpp) {
        compile_cpp("test_durable_outbox.cpp", &binary).await;
    }
    if matches!(sender, Sender::Erlang) {
        compile_erlang(
            dir,
            &[
                "parrot_trace.erl",
                "parrot_outbox.erl",
                "tests/test_outbox_sender.erl",
            ],
        )
        .await;
    }

    let creds =
        lite_tls::tls_test_nodes(&[("rust.test", "rust.test"), ("reader.test", "reader.test")]);
    fs::create_dir(dir.join("client-tls")).unwrap();
    for (name, data) in [
        ("cert", &creds[0].cert_pem),
        ("key", &creds[0].key_pem),
        ("ca", &creds[0].ca_pem),
        ("client-tls/cert.pem", &creds[1].cert_pem),
        ("client-tls/key.pem", &creds[1].key_pem),
        ("client-tls/ca.pem", &creds[1].ca_pem),
    ] {
        fs::write(dir.join(name), data).unwrap();
    }
    let launch = |phase: &str, port: &str| {
        let mut command = match sender {
            Sender::Python => python_program("run_durable_outbox.py"),
            Sender::Cpp => cpp_program(&binary),
            Sender::Jvm => jvm_program("parrot.protocol.jvm.RustOutboxSender"),
            Sender::Erlang => erlang_program(dir, "test_outbox_sender", "parrot-erl-outbox"),
        };
        command
            .arg(dir)
            .arg(port)
            .arg(phase)
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    tokio::time::timeout(Duration::from_secs(45), async {
        for phase in ["commit", "recover"] {
            let mut command = Command::new(&executable);
            command
                .args(["--include-ignored", "--exact", test_name, "--nocapture"])
                .env(PEER, dir)
                .env_remove(CRASH)
                .kill_on_drop(true);
            if phase == "commit" {
                command.env(CRASH, "1");
            }
            let mut server = command.spawn().unwrap();
            wait_for_file(&mut server, &dir.join("port")).await;
            let port = fs::read_to_string(dir.join("port")).unwrap();
            let mut client = launch(phase, &port);
            if phase == "commit" {
                wait_for_file(&mut client, &dir.join("pending")).await;
                assert_eq!(server.wait().await.unwrap().code(), Some(86));
                if matches!(sender, Sender::Erlang) {
                    kill_port(&dir.join("native-pid")).await;
                    wait_for_file(&mut client, &dir.join("port-gone")).await;
                }
                client.kill().await.unwrap();
            } else {
                assert!(client.wait().await.unwrap().success());
                server.kill().await.unwrap();
                if matches!(sender, Sender::Erlang) {
                    let mut vm = launch("abandon", &port);
                    wait_for_file(&mut vm, &dir.join("vm-ready")).await;
                    vm.kill().await.unwrap();
                }
                assert!(launch("inspect", &port).wait().await.unwrap().success());
            }
            fs::remove_file(dir.join("port")).unwrap();
        }
        let mut inbox = durable_counter::open(dir).await;
        assert_eq!(inbox.handle().snapshot().state.as_ref(), &[10], "duplicate or lost business effect");
        inbox.close().await.unwrap();
        let client = match sender { Sender::Python => "PYTHON", Sender::Cpp => "CPP", Sender::Jvm => "JVM", Sender::Erlang => "ERLANG" };
        verify_outbox_parent(dir, client);
        println!("{client}-OUTBOX PASS accepted 1/acked 0 at crash, automatic replay, persisted 2/2, business total 10");
    }).await.expect("durable outbox process recovery deadline");
}

fn verify_outbox_parent(dir: &Path, client: &str) {
    use serde_json::{Value, json};
    let receipts = dir.join("trace-receipts/transactions.jsonl");
    let rows: Vec<Value> = fs::read_to_string(&receipts)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let trace = json!([7u8, 0].repeat(8));
    let parent = json!([8u8, 0].repeat(4));
    let deliveries: Vec<_> = rows
        .iter()
        .filter(|r| r["event"] == "received" && r["sequence"] == 1)
        .collect();
    assert!(deliveries.len() >= 2);
    assert_ne!(
        deliveries.first().unwrap()["pid"],
        deliveries.last().unwrap()["pid"]
    );
    for attempt in &deliveries {
        assert_eq!(
            attempt["trace"], trace,
            "replayed request lost its original trace"
        );
        assert_eq!(attempt["span"], parent);
    }
    let transitions: Vec<_> = rows.iter().filter(|r| r["event"] == "transition").collect();
    assert_eq!(transitions.len(), 2);
    assert_eq!(transitions[0]["sequence"], 1);
    assert_eq!(transitions[0]["pid"], deliveries[0]["pid"]);
    assert_eq!(transitions[0]["trace"], trace);
    assert_eq!(transitions[0]["parent"], parent);
    let span: [u8; 8] = serde_json::from_value(transitions[0]["span"].clone()).unwrap();
    assert_ne!(span, [0; 8]);
    assert_ne!(transitions[0]["span"], parent);
    assert_eq!(transitions[1]["sequence"], 2);
    assert_eq!(transitions[1]["pid"], deliveries.last().unwrap()["pid"]);
    assert!(
        rows.iter()
            .any(|r| r["event"] == "received" && r["sequence"] == 2)
    );
    for row in rows.iter().filter(|r| r["sequence"] == 2) {
        assert!(row["trace"].is_null() && row["span"].is_null() && row["parent"].is_null());
    }
    if let Some(output) = std::env::var_os("PARROT_OUTBOX_PARENT_EVIDENCE") {
        fs::create_dir_all(&output).unwrap();
        fs::copy(receipts, Path::new(&output).join(format!("{client}.jsonl"))).unwrap();
    }
}
