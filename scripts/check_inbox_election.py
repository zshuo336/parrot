#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Process harness for the parrot-node directory_cluster_process inbox election test."""

from contextlib import ExitStack
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import time
from unittest import TestCase


def wait_for(check, timeout=60):
    end = time.monotonic() + timeout
    while not check():
        if time.monotonic() >= end:
            raise TimeoutError("election test checkpoint timed out")
        time.sleep(0.03)


def runner():
    root = Path(os.environ["ELECTION_ROOT"])
    bin_path = os.environ["ELECTION_APP"]
    who = os.environ["CANDIDATE"]
    args = sys.argv[1:]
    if args[0] == "inbox-authority":
        (root / (who + ".pid")).write_text(str(os.getpid()))
    elif "second/target" in args[args.index("--directory") + 1]:
        if who == "primary" and "--publish" in args:
            (root / "delayed.json").write_text(json.dumps(args))
            wait_for((root / "deliver").exists)
        if who == "backup" and "--claim-target" in args:
            subprocess.run([bin_path, *args], check=True)
            (root / "claimed").touch()
            wait_for((root / "finish").exists)
            return
    os.execv(bin_path, [bin_path, *args])


def stop(process):
    if process.poll() is None:
        os.killpg(process.pid, signal.SIGKILL)
    process.wait(timeout=5)


def exercise(root, binary):
    check = TestCase()
    exchange = os.environ.get("PARROT_CROSS_HOST_EXCHANGE")
    coordinator = Path(__file__).resolve().parents[1] / "tools/migrate_inbox_cohort.py"
    wrapper = root / "test-runner"
    shutil.copyfile(__file__, wrapper)
    wrapper.chmod(0o700)
    plan = {}
    for name in ("first", "second"):
        work = root / name
        target = work / "target"
        target.mkdir()
        for kind, directory in (("source", work / "source"), ("target", target / "live/orders")):
            template = Path(__file__).resolve().parents[1] / "crates/parrot-app/examples/transactional-inbox.app.toml"
            manifest = template.read_text().replace("/var/lib/parrot/warehouse/orders", str(directory))
            (work / (kind + ".toml")).write_text(manifest.replace('node_id = "warehouse"', f'node_id = "{name}"'))
        plan[name] = dict(runner=str(wrapper), manifest=str(work / "target.toml"),
                          directory=str(target), transfers=str(work / "transfers.json"))
    (root / "plan.json").write_text(json.dumps(plan))
    base = [sys.executable, str(coordinator), "--plan", str(root / "plan.json"), "--directory-group",
            "singleton-process", "--election-name", "cutover", "--authority-runner", str(wrapper)]
    env = {**os.environ, "ELECTION_ROOT": str(root), "ELECTION_APP": str(binary)}

    def invoke(action, who, cfg):
        if exchange and action == "publish" and who == "primary":
            return subprocess.Popen([sys.executable, __file__, "external-primary", exchange, str(root)],
                start_new_session=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        return subprocess.Popen([*base, action, "--controller-config", str(root / (cfg + ".toml"))],
            cwd=root / who, start_new_session=True, env={**env, "CANDIDATE": who},
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def successful(p):
        out, err = p.communicate(timeout=75)
        check.assertEqual(p.returncode, 0, err)
        return out

    for who in ("primary","backup"):
        (root / who).mkdir()
    with ExitStack() as stack:
        prepare = invoke("prepare", "primary", "controller-a.test")
        stack.callback(stop, prepare)
        tickets = json.loads(successful(prepare))
        for name, group in tickets.items():
            work = root / name
            result = subprocess.check_output([binary, "migrate-inbox", "--manifest", work / "source.toml",
                "--component", "orders", "--seal-for", group["orders"]], text=True)
            snap, receipt = result.splitlines()
            (work / "transfers.json").write_text(json.dumps({"orders":{
                "snapshot":snap.split(" ",1)[1],"receipt":receipt.split(" ",1)[1]}}))
        primary = invoke("publish","primary","controller-a.test")
        stack.callback(stop, primary)
        wait_for(lambda: (root/"delayed.json").exists() or primary.poll() is not None)
        if primary.poll() is not None:
            raise AssertionError(primary.communicate())
        primary_term = json.loads((root/"second/target/group.json").read_text())["target_control"]["epoch"]
        check.assertTrue((root/"first/target/live/orders/inbox.state").is_file())
        check.assertFalse((root/"second/target/live/orders").exists())
        delayed = json.loads((root/"delayed.json").read_text())
        prefix = delayed[:delayed.index("--publish")]
        premature = subprocess.run([binary,*prefix,"--claim-source"],capture_output=True,text=True,timeout=10)
        check.assertNotEqual(premature.returncode, 0, premature)
        check.assertIn("only a published source", premature.stderr)
        backup = invoke("publish","backup","controller-b.test")
        stack.callback(stop, backup)
        wait_for((root/"backup.pid").exists)
        time.sleep(1)
        check.assertFalse((root/"claimed").exists())
        check.assertIsNone(backup.poll())
        # Stop renewal without releasing the delayed participant process.
        helper = None
        if exchange:
            (Path(exchange) / "disconnect").touch()
            wait_for((Path(exchange) / "disconnected").exists)
        else:
            helper = int((root/"primary.pid").read_text())
            os.kill(helper, signal.SIGSTOP)
        try:
            for name in plan:
                (root/name/"transfers.json").unlink()
            wait_for(lambda: (root/"claimed").exists() or backup.poll() is not None)
            if backup.poll() is not None:
                raise AssertionError(backup.communicate())
            new_term = json.loads((root/"second/target/group.json").read_text())["target_control"]["epoch"]
            check.assertGreater(new_term, primary_term)
            if helper is not None:
                os.kill(helper, signal.SIGCONT)
            else:
                (Path(exchange) / "backup-claimed").touch()
                wait_for((Path(exchange) / "reconnected").exists)
            (root/"deliver").touch()
            _, err = primary.communicate(timeout=10)
            check.assertNotEqual(primary.returncode, 0, err)
            check.assertIn("stale or missing inbox controller", err)
            stale = json.loads((root/"delayed.json").read_text())
            del stale[stale.index("--epoch"):stale.index("--epoch")+2]
            bypass = subprocess.run([binary,*stale],capture_output=True,text=True,timeout=10)
            check.assertNotEqual(bypass.returncode, 0, bypass)
            check.assertIn("stale or missing inbox controller", bypass.stderr)
            check.assertFalse((root/"second/target/live/orders").exists())
            (root/"finish").touch()
            publication = successful(backup)
            check.assertEqual(publication.splitlines(), ["published second", "cohort published"])
            check.assertTrue((root/"second/target/live/orders/inbox.state").is_file())
            print(f"controller epochs {primary_term} -> {new_term}; delayed publication and unversioned replay refused")
        finally:
            if helper is not None and primary.poll() is None:
                try:
                    os.kill(helper, signal.SIGCONT)
                except ProcessLookupError:
                    pass


if __name__ == "__main__":
    if Path(sys.argv[0]).name == "test-runner":
        runner()
    elif sys.argv[1] == "external-primary":
        exchange = Path(sys.argv[2])
        (exchange / "fixture").write_text(sys.argv[3])
        result = exchange / "primary-result.json"
        wait_for(result.exists, timeout=100)
        code, out, err = json.loads(result.read_text())
        sys.stdout.write(out)
        sys.stderr.write(err)
        sys.exit(code)
    else:
        exercise(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve())
