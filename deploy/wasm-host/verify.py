# SPDX-License-Identifier: AGPL-3.0-only
"""Exercise the production Compose service in a disposable Linux project."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import time
import uuid


def run(*args, env=None, timeout=90):
    return subprocess.check_output(args, text=True, env=env, timeout=timeout).strip()


PROBE = "enabled::probe_supervised_host_after_start"


def require(condition, detail):
    if not condition:
        raise RuntimeError(str(detail))


def read_observation(result):
    lines = result.splitlines()
    summaries = [line for line in lines if line.startswith("test result:")]
    require(lines.count(f"test {PROBE} ... ok") == 1 and len(summaries) == 1
            and summaries[0].startswith("test result: ok. 1 passed; 0 failed; 0 ignored;"),
            f"missing named Wasm probe result: {result}")
    samples = [line.removeprefix("WASM_PROBE ") for line in lines if line.startswith("WASM_PROBE ")]
    require(len(samples) == 1, f"expected one business observation: {result}")
    observation = json.loads(samples[0])
    require(observation == {"counter": [0, 7], "sum": 32640}, observation)
    require(all(type(value) is int for value in [*observation["counter"], observation["sum"]]),
            observation)
    return observation


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", required=True, help="local image with /usr/local/bin/app")
    parser.add_argument("--probe", required=True, type=Path, help="Linux wasm_assembly test binary")
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[2]
    fixtures = root / "crates/parrot-wasm/tests/fixtures"
    project = "parrot-wasm-test-" + uuid.uuid4().hex
    with tempfile.TemporaryDirectory(prefix=project) as tmp:
        bundle = Path(tmp)
        bundle.chmod(0o755)
        manifest = ['name = "supervised"', 'version = "1.0.0"']
        for name, filename in [("sum", "gc-sum.wat"), ("counter", "fixture-component.wasm")]:
            artifact = bundle / filename
            shutil.copyfile(fixtures / filename, artifact)
            artifact.chmod(0o644)
            digest = hashlib.sha256(artifact.read_bytes()).hexdigest()
            manifest.extend(["[[components]]", f'name = "{name}"', 'engine = "parrot"',
                             f'artifact = {{ Wasm = {{ digest = "{digest}", uri = "file:///application/{filename}" }} }}'])
        (bundle / "application.toml").write_text("\n".join(manifest) + "\n")
        (bundle / "application.toml").chmod(0o644)
        with socket.socket() as reserve:
            reserve.bind(("127.0.0.1", 0))
            address = "127.0.0.1:" + str(reserve.getsockname()[1])
        env = dict(os.environ, PARROT_WASM_BUNDLE=tmp, PARROT_WASM_BIND=address,
                   PARROT_WASM_HOST_IMAGE=args.image, PARROT_WASM_HOST_MEMORY="512m",
                   PARROT_WASM_EPOCH_TICKS="1000")
        def compose(*command):
            return run("docker", "compose", "-f", str(root / "deploy/wasm-host/compose.yaml"),
                       "-p", project, *command, env=env)

        def inspect(cid):
            return json.loads(run("docker", "inspect", cid))[0]

        def wait(cid, predicate):
            until = time.monotonic() + 60
            while time.monotonic() < until:
                record = inspect(cid)
                if predicate(record):
                    return record
                time.sleep(0.2)
            raise RuntimeError(f"container did not converge: {record['State']}")

        def sample(cid):
            record = inspect(cid)
            require(record["State"]["Health"]["Status"] == "healthy", record["State"])
            result = run("docker", "run", "--rm", "--network", "host",
                         "-e", "PARROT_TEST_WASM_HOST=" + address,
                         "-v", f"{args.probe.resolve(strict=True)}:/probe:ro",
                         "--entrypoint", "/probe", args.image, "--exact",
                         PROBE, "--ignored", "--nocapture", "--test-threads=2")
            observation = read_observation(result)
            values = run("docker", "exec", cid, "cat", "/sys/fs/cgroup/memory.max",
                         "/sys/fs/cgroup/memory.swap.max", "/sys/fs/cgroup/memory.peak").splitlines()
            limit, swap, peak = map(int, values)
            require(limit == 512 * 1024**2 and swap == 0 and 0 < peak <= limit, values)
            return dict(start=record["State"]["StartedAt"], restarts=record["RestartCount"],
                        limit=limit, swap=swap, peak=peak, probe_output=result, **observation)

        try:
            compose("up", "-d", "--wait", "--wait-timeout", "60")
            cid = compose("ps", "-q", "wasm-host")
            before = sample(cid)
            require(before["restarts"] == 0, before)
            # Signal the app child in *this* test container. Docker's init
            # forwards its exit status to the supervisor.
            run("docker", "exec", cid, "sh", "-ec",
                'for f in /proc/[0-9]*/comm; do if [ "$(cat "$f")" = app ]; then '
                'pid=${f%/comm}; kill -KILL "${pid#/proc/}"; exit 0; fi; done; exit 1')
            wait(cid, lambda r: r["RestartCount"] == 1 and r["State"].get("Health", {}).get("Status") == "healthy")
            restarted = sample(cid)
            require(restarted["start"] != before["start"], restarted)

            # The same valid bundle under a deliberately insufficient
            # cold-start budget. Verify the kernel outcome and retry ceiling.
            env["PARROT_WASM_HOST_MEMORY"] = "6m"
            compose("up", "-d", "--force-recreate")
            small = compose("ps", "-aq", "wasm-host")
            last = wait(small, lambda r: r["State"]["Status"] == "exited" and r["RestartCount"] == 3)
            require(last["State"]["OOMKilled"] and last["State"]["ExitCode"] == 137, last["State"])
            require(last["HostConfig"]["Memory"] == 6 * 1024**2, last["HostConfig"]["Memory"])
            ip, port = address.split(":")
            with socket.socket() as probe:
                probe.settimeout(2)
                require(probe.connect_ex((ip, int(port))) != 0, "OOM endpoint is still listening")
            env["PARROT_WASM_HOST_MEMORY"] = "512m"
            compose("up", "-d", "--wait", "--wait-timeout", "60")
            restored = sample(compose("ps", "-q", "wasm-host"))
            require(restored["restarts"] == 0, restored)
            print(json.dumps(dict(initial=before, restarted=restarted, restored=restored,
                                  oom=dict(bytes=last["HostConfig"]["Memory"], restarts=last["RestartCount"],
                                           exit=last["State"]["ExitCode"], killed=last["State"]["OOMKilled"]))))
        finally:
            compose("down", "--timeout", "30")


if __name__ == "__main__":
    main()
