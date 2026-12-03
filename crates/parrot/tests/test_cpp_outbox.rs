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
    if matches!(sender, Sender::Cpp) {
        compile_cpp("test_durable_outbox.cpp", &binary).await;
    }
    if matches!(sender, Sender::Erlang) {
        compile_erlang(dir, &["parrot_outbox.erl", "tests/test_outbox_sender.erl"]).await;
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
        println!("{client}-OUTBOX PASS accepted 1/acked 0 at crash, automatic replay, persisted 2/2, business total 10");
    }).await.expect("durable outbox process recovery deadline");
}
