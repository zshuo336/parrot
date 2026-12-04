# SPDX-License-Identifier: AGPL-3.0-only
"""Exercise a host-wide Wire reload and two-generation replay through two Hubs."""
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
from multihub_capture import FIRST, SECOND, PREFIX
from routed_host_cli import host, manifest, wait_for
from routed_replay_cli import certificates
from routed_selection import add_other, invoke


def run(stock, app, root, scheme, evidence):
    certificates(root, extra_hubs=(SECOND,))
    names = ("counter", "other")
    keys = {}
    for name in names:
        old, new, active = [root / (name + "-" + generation) for generation in ("old", "new", "active")]
        old.write_bytes(os.urandom(32))
        new.write_bytes(os.urandom(32))
        active.write_bytes(old.read_bytes())
        keys[name] = old, new, active
    captures = [root / (n + ".jsonl") for n in (FIRST, SECOND)]
    with host(app, manifest(root, FIRST, scheme), "--record", captures[0]) as (addr, _):
        first_seed = f"{scheme}://{FIRST}@{addr}"
        source = manifest(root, "source.test", scheme, first_seed)
        second = manifest(root, SECOND, scheme, first_seed, hub=True)
        with host(app, second, "--record", captures[1], "--publish-route-prefix", PREFIX) as (addr, _):
            second_seed = f"{scheme}://{SECOND}@{addr}"
            target = manifest(root, "target.test", scheme, second_seed)
            add_other(target)
            direct = source.with_name("via-second.toml")
            direct.write_text(source.read_text().replace(first_seed, second_seed))
            flags = [s for n in names for s in ("--routed-component", n, "source.test", keys[n][2])]
            with host(app, target, *flags) as (_, process):
                def call(name, generation, delta, expected=None):
                    origin, hub = (direct, SECOND) if expected is None else (source, FIRST)
                    args = [stock, "routed-call", origin, hub, PREFIX + "/" + name,
                            keys[name][generation], "ask", TYPE, bytes([2 * delta]).hex()]
                    if expected is None:
                        invoke(*args, error="auth")
                    else:
                        reply = json.loads(invoke(*args))
                        assert reply == {"type_key": TYPE, "payload_hex": bytes([2 * expected]).hex()}, reply

                def reload(expected):
                    log = target.parent / "host.log"
                    offset = log.stat().st_size
                    process.send_signal(signal.SIGHUP)
                    wait_for(lambda: expected in log.read_bytes()[offset:].decode(), log.read_text)

                # Probe another address under the advertised prefix, without changing either counter.
                deadline = time.monotonic() + 20
                while True:
                    probe = subprocess.run([stock, "routed-call", source, FIRST, PREFIX + "/readiness",
                                            keys["counter"][0], "ask", TYPE, "00"], text=True,
                                           capture_output=True, timeout=15)
                    assert probe.returncode, probe.stdout
                    if "Actor not found:" in probe.stderr and "/readiness" in probe.stderr:
                        break
                    assert "no route to target.test" in probe.stderr and time.monotonic() < deadline, probe.stderr
                    time.sleep(.1)
                for n in names:
                    call(n, 0, 1, 1)
                keys["counter"][2].write_bytes(keys["counter"][1].read_bytes())
                keys["other"][2].write_bytes(b"short")
                reload("reload rejected")
                for n in names:
                    call(n, 0, 2, 3)
                    call(n, 1, 7)
                keys["other"][2].write_bytes(keys["other"][1].read_bytes())
                reload("Wire key reloaded")
                for n in names:
                    call(n, 0, 7)
                    call(n, 1, 3, 6)
    if evidence:
        evidence.mkdir(parents=True)
        for path in captures:
            shutil.copyfile(path, evidence / path.name)
    journals = {"counter": "actor.log", "other": "other.log"}
    for name, filename in journals.items():
        online = target.parent / filename
        assert online.read_text().splitlines() == [
            "started", "handling 1", "value 1", "handling 2", "value 3",
            "handling 3", "value 6", "stopped", "disposed"]
        if evidence:
            shutil.copyfile(online, evidence / (name + "-online.log"))
        for history in (False, True):
            fresh = application(root / (name + "-" + str(history)), "fresh")
            add_other(fresh)
            report = fresh.parent / "report.json"
            invoke(app, "replay", "--manifest", fresh, "--input", captures[0], "--report", report,
                   "--select-routed-wire", FIRST, "source.test", PREFIX + "/" + name, keys[name][1],
                   "--next-routed-hub", SECOND, captures[1], "--direction", "rx",
                   *(("--wire-archive-key", keys[name][0]) if history else ()),
                   error=None if history else "auth")
            if history:
                data = json.loads(report.read_bytes())
                assert data["status"] == "succeeded" and data["delivered"] == 3
                assert [(r["type_key"], r["payload_hex"]) for r in data["replies"]] == [
                    (TYPE, h) for h in ("02", "06", "0c")]
                assert (fresh.parent / filename).read_bytes() == online.read_bytes()
                unselected = next(p for p in journals.values() if p != filename)
                assert (fresh.parent / unselected).read_text().splitlines() == ["started", "stopped", "disposed"]
                if evidence:
                    shutil.copyfile(report, evidence / (name + "-replay.json"))
                    shutil.copyfile(fresh.parent / filename, evidence / (name + "-replay.log"))
            else:
                assert not report.exists() and all(not (fresh.parent / f).exists() for f in journals.values())
    print(f"{scheme}: both previous keys survived rejected reload; both new keys served after retry; "
          "two-Hub replay reproduced both journals; missing archive keys rejected before delivery")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Python assertions required")
    output = os.getenv("PARROT_ROUTED_ROTATION_EVIDENCE")
    for transport in ("tcp", "quic"):
        with tempfile.TemporaryDirectory() as directory:
            run(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve(), Path(directory), transport,
                Path(output) / transport if output else None)
