# SPDX-License-Identifier: AGPL-3.0-only
"""Run the stock sender, a recording Hub and an application-owned counter."""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time

from live_wire_protection import TYPE, application
from routed_replay_cli import certificates


def manifest(root, node, scheme, seed=None, *, hub=False):
    path = application(root / (node + "-app"), node, seed)
    path.write_text(path.read_text().replace("scheme='tcp'", f"scheme='{scheme}'"))
    with path.open("a") as stream:
        if hub or node == "hub.test":
            stream.write("topology_role='hub'\n")
        stream.write("[config_overlay.topology]\nmode='hub'\n")
        stream.write("[config_overlay.remote.security]\nmode='mtls'\n")
        for field, file in [("cert_path", root/node/"cert.pem"), ("key_path", root/node/"key.pem"),
                            ("ca_path", root/"ca.pem")]:
            stream.write(f"{field}={json.dumps(str(file))}\n")
    return path


def wait_for(predicate, detail):
    end = time.monotonic() + 15
    while not predicate():
        assert time.monotonic() < end, detail()
        time.sleep(.02)


@contextmanager
def host(binary, path, *args):
    ready, log = path.parent/"ready", path.parent/"host.log"
    with log.open("w") as output:
        proc = subprocess.Popen([binary, "run", "--manifest", path, *args], stdout=output, stderr=output,
                                env=dict(os.environ, PARROT_APP_READY_FILE=str(ready)))
        try:
            wait_for(lambda: ready.exists() or proc.poll() is not None, log.read_text)
            assert proc.poll() is None, log.read_text()
            yield ready.read_text().strip(), proc
        finally:
            if proc.poll() is None:
                proc.terminate()
            try:
                assert proc.wait(20) == 0, log.read_text()
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
                raise


def run(stock, app, root, scheme):
    certificates(root)
    active, old, new = (root / name for name in ("active", "old", "new"))
    old.write_bytes(os.urandom(32))
    new.write_bytes(os.urandom(32))
    active.write_bytes(old.read_bytes())
    capture = root / "hub.jsonl"
    with host(app, manifest(root, "hub.test", scheme), "--record", capture) as (addr, _):
        seed = scheme + "://hub.test@" + addr
        source = manifest(root, "source.test", scheme, seed)
        target = manifest(root, "target.test", scheme, seed)
        bad = subprocess.run([app, "run", "--manifest", target, "--routed-component", "unknown",
                              "source.test", active], capture_output=True, text=True, timeout=15)
        assert bad.returncode and "unknown routed component" in bad.stderr
        assert not (target.parent / "actor.log").exists()
        with host(app, target, "--routed-component", "counter", "source.test", active) as (target_addr, process):
            # A normal, mutually authenticated direct actor call has no
            # endpoint credential. Its business message must never be handled.
            direct = source.with_name("direct.toml")
            direct.write_text(source.read_text().replace(seed, scheme + "://target.test@" + target_addr))
            normal = root/"ordinary.jsonl"
            report = root/"ordinary-report.json"
            subprocess.run([app, "capture", normal], capture_output=True, check=True, timeout=15)
            denied = subprocess.run([app, "replay", "--manifest", direct, "--input", normal, "--report", report,
                                     "--remote-node", "target.test", "--target-node", "capture-server"],
                                    capture_output=True, text=True, timeout=15)
            assert denied.returncode and "carrier" in denied.stderr, denied.stderr
            assert json.loads(report.read_text())["delivered"] == 0
            assert (target.parent/"actor.log").read_text().splitlines() == ["started"]

            def call(mode, payload, key, expected=None):
                result = subprocess.run([stock, "routed-call", source, "hub.test", "parrot://target.test/user/counter",
                                         key, mode, TYPE, payload], capture_output=True, text=True, timeout=15)
                if expected is None:
                    assert result.returncode == 0, result.stderr
                    return json.loads(result.stdout)
                assert result.returncode and expected in result.stderr, result.stderr

            assert call("tell", "04", old) == {"completed": True}
            assert call("ask", "06", old) == {"type_key": TYPE, "payload_hex": "0a"}
            call("ask", "0e", new, "auth")
            active.write_bytes(b"short")
            process.send_signal(signal.SIGHUP)
            log = target.parent/"host.log"
            wait_for(lambda: "reload rejected" in log.read_text(), log.read_text)
            assert call("ask", "02", old)["payload_hex"] == "0c"
            os.replace(new, active)
            process.send_signal(signal.SIGHUP)
            wait_for(lambda: "Wire key reloaded" in log.read_text(), log.read_text)
            call("ask", "0e", old, "auth")
            assert call("ask", "08", active)["payload_hex"] == "14"
    journal = target.parent/"actor.log"
    assert journal.read_text().splitlines() == ["started","handling 2","value 2","handling 3","value 5",
                                               "handling 1","value 6","handling 4","value 10","stopped","disposed"]
    assert (root/"hub.test-app/actor.log").read_text().splitlines() == ["started","stopped","disposed"]
    rows = [json.loads(line) for line in capture.read_bytes().splitlines()]
    assert rows[-1]["end"]["complete"] and rows[-1]["end"]["stats"]["lost"] == 0
    frames = [row["frame"] for row in rows if "frame" in row]
    assert all(TYPE not in frame["type_key"] for frame in frames)
    for peer in ("target.test", "source.test"):
        assert any("RoutedWire" in f["type_key"] and f["wire"]["peer_node"] == peer for f in frames)
    if out := os.environ.get("PARROT_ROUTED_HOST_EVIDENCE"):
        dest = Path(out)/scheme
        dest.mkdir(parents=True)
        for path,name in [(capture,"hub.jsonl"),(journal,"target.log"),(root/"hub.test-app/actor.log","hub.log")]:
            shutil.copyfile(path,dest/name)
    print(f"{scheme}: stock sender through native Hub: completed TELL, ASK values 5, 6, 10; old/wrong keys and ordinary calls rejected")
    print("invalid replacement preserved old key; target retired; zero Hub handler calls; complete two-link capture")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Python assertions required")
    for scheme in ("tcp", "quic"):
        with tempfile.TemporaryDirectory() as path:
            run(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve(), Path(path), scheme)
