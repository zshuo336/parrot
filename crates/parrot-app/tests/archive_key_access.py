# SPDX-License-Identifier: AGPL-3.0-only
"""Exercise archive custody with two UIDs in a disposable Linux container."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import pwd
import shutil
import subprocess
import tempfile

from live_wire_protection import application
from multihub_capture import ACTOR, FIRST, SECOND
from routed_key_rotation import run as routed_capture
from wire_key_rotation import run as direct_capture


def check_access(app, root, current, previous, captures, flags, expected, values, evidence):
    reader = pwd.getpwnam("nobody")
    assert reader.pw_uid != 0 and reader.pw_gid != 0
    os.chown(root, 0, reader.pw_gid)
    root.chmod(0o710)

    def publish(source, name):
        dest = root / name
        shutil.copyfile(source, dest)
        os.chown(dest, 0, reader.pw_gid)
        dest.chmod(0o640)
        return dest

    current = publish(current, "current.key")
    previous = publish(previous, "archive.key")
    for source, name in captures:
        publish(source, name)
    evidence.mkdir()
    results = []
    for stage, granted in [("withheld", False), ("granted", True), ("revoked", False), ("restored", True)]:
        previous.chmod(0o640 if granted else 0o600)
        case = root / stage
        manifest = application(case, "fresh")
        os.chown(case, reader.pw_uid, reader.pw_gid)
        case.chmod(0o700)
        manifest.chmod(0o644)
        report = case / "report.json"
        ledger = case / "actor.log"
        proc = subprocess.run(
            [app, "replay", "--manifest", manifest, "--input", root / captures[0][1],
             "--report", report, *flags, current, "--wire-archive-key", previous,
             *(["--next-routed-hub", SECOND, root / captures[1][1]] if len(captures) == 2 else [])],
            cwd=case, user=reader.pw_uid, group=reader.pw_gid, extra_groups=[],
            env=dict(os.environ, HOME=str(case), LANG="C", LC_ALL="C"),
            capture_output=True, text=True, timeout=25)
        if granted:
            assert proc.returncode == 0, proc.stderr
            received = json.loads(report.read_bytes())
            assert received["status"] == "succeeded" and received["delivered"] == len(values)
            assert [r["payload_hex"] for r in received["replies"]] == values
            assert ledger.read_bytes() == expected.read_bytes()
            assert ledger.stat().st_uid == report.stat().st_uid == reader.pw_uid
            assert report.stat().st_mode & 0o077 == 0
            shutil.copyfile(report, evidence / (stage + "-report.json"))
            shutil.copyfile(ledger, evidence / (stage + "-actor.log"))
        else:
            assert proc.returncode != 0 and "Permission denied" in proc.stderr, proc.stderr
            assert set(case.iterdir()) == {manifest}, list(case.iterdir())
        results.append(dict(stage=stage, exit_code=proc.returncode, stderr=proc.stderr.strip(),
                            archive_mode=oct(previous.stat().st_mode & 0o777),
                            report=report.exists(), ledger=ledger.exists()))
    for source, name in captures:
        shutil.copyfile(source, evidence / name)
    shutil.copyfile(expected, evidence / "online.log")
    (evidence / "access.json").write_text(json.dumps(dict(
        uid=reader.pw_uid, gid=reader.pw_gid, key_owner=previous.stat().st_uid,
        executable_sha256=hashlib.sha256(app.read_bytes()).hexdigest(), stages=results,
    ), indent=2) + "\n")
    print(evidence.name, "withheld, granted, revoked, restored: same capture and keys", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("stock", type=Path)
    parser.add_argument("app", type=Path)
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    if os.geteuid() != 0:
        parser.error("the fixture issuer needs distinct file ownership; run inside a disposable Linux container")
    app, stock = args.app.resolve(), args.stock.resolve()
    args.out.mkdir()
    for mode in ("direct", "tcp", "quic"):
        with tempfile.TemporaryDirectory() as live, tempfile.TemporaryDirectory() as archive:
            root = Path(live)
            if mode == "direct":
                direct_capture(app, root)
                check_access(app, Path(archive), root/"current.key", root/"previous.key",
                             [(root/"mixed/capture.jsonl", "capture.jsonl")],
                             ["--protected-wire", "server", "client"], root/"mixed/actor.log",
                             ["04", "0a", "12", "1c"], args.out/mode)
            else:
                routed_capture(stock, app, root, mode, None)
                check_access(app, Path(archive), root/"counter-new", root/"counter-old",
                             [(root/(FIRST+".jsonl"), "first.jsonl"), (root/(SECOND+".jsonl"), "second.jsonl")],
                             ["--select-routed-wire", FIRST, "source.test", ACTOR], root/"target.test-app/actor.log",
                             ["02", "06", "0c"], args.out/mode)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Python assertions required")
    main()
