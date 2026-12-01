#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Run the inbox election contract with the primary on this Unix host.

The Linux SSH host needs Docker, socat, the fixture's source tree and a
compatible release build containing parrot-node, parrot-app and its test.
Only the three voter paths are disconnected. SSH participant operations
and the standby's own loopback voter connections stay available.
"""

import argparse
from contextlib import closing, ExitStack
import hashlib
import json
from pathlib import Path
import platform
import re
import selectors
import shlex
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import uuid

from check_inbox_cross_host import require, run, terminate
from check_inbox_election import stop


class VoterLinks:
    def __init__(self, ports, remote):
        self.remote = remote
        self.stop = threading.Event()
        self.streams = []
        self.selector = selectors.DefaultSelector()
        self.thread = threading.Thread(target=self.accept)
        try:
            for port in ports:
                listener = socket.create_server(("127.0.0.1", port))
                self.selector.register(listener, selectors.EVENT_READ, port)
            self.thread.start()
        except BaseException:
            self.close()
            raise

    def accept(self):
        while not self.stop.is_set():
            for key, _ in self.selector.select(timeout=.1):
                client, address = key.fileobj.accept()
                # The mux master can retain its copy of the descriptor when
                # the ssh client exits. Keep ours to shut down both directions.
                process = subprocess.Popen(self.remote("socat", "STDIO", f"TCP4:127.0.0.1:{key.data}"),
                                           stdin=client, stdout=client)
                self.streams.append((client, process, key.data, address))

    def close(self):
        self.stop.set()
        if self.thread.is_alive():
            self.thread.join()
        for key in list(self.selector.get_map().values()):
            key.fileobj.close()
        self.selector.close()
        live = []
        for client, process, port, _ in self.streams:
            if process.poll() is None:
                live.append(port)
            try:
                client.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            client.close()
            terminate(process)
        self.live_at_close = live


def exercise(args):
    ssh = ["ssh", "-T", "-S", args.control, "-o", "BatchMode=yes", "-p", str(args.port), "--", args.host]

    def remote(*cmd):
        return [*ssh, shlex.join(cmd)]

    name = "parrot-election-" + uuid.uuid4().hex

    def inside(*cmd):
        return remote("docker", "exec", "-i", name, *cmd)

    def receive(path, data):
        run(inside("sh", "-ec", 'cat > "$1.tmp"; mv "$1.tmp" "$1"', "receive", path), data)

    def wait_file(path, test):
        deadline = time.monotonic() + 75
        while time.monotonic() < deadline:
            result = subprocess.run(inside("test", "-f", path), timeout=10)
            if result.returncode == 0:
                return
            require(result.returncode == 1 and test.poll() is None, f"fixture exited before {path}")
            time.sleep(.15)
        raise TimeoutError(path)

    script = Path(__file__).resolve().with_name("check_inbox_election.py")
    coordinator = script.parent.parent / "tools/migrate_inbox_cohort.py"
    app = "/build/release/parrot-app"
    report = dict(local=platform.uname()._asdict(), linux=run(remote("uname", "-snrm")).decode().strip(),
                  local_app=hashlib.sha256(args.local.read_bytes()).hexdigest())
    with ExitStack() as stack:
        run(remote("docker", "run", "-d", "--rm", "--name", name, "--network", "host", "--read-only",
                   "--tmpfs", "/tmp:exec,mode=1777", "--tmpfs", "/exchange:mode=0700",
                   "--tmpfs", "/workspace/scripts:mode=0755",
                   "-v", f"{args.build}:/build:ro", "-v", f"{args.source}:/workspace:ro",
                   "--entrypoint", "sleep", args.image, "300"))
        stack.callback(run, remote("docker", "rm", "-f", name))
        harness = "/workspace/scripts/check_inbox_election.py"
        receive(harness, script.read_bytes())
        require(run(inside("cat", "/workspace/tools/migrate_inbox_cohort.py")) == coordinator.read_bytes(),
                "controller implementations differ between hosts")
        fixture = "/build/release/deps/" + args.fixture
        report["linux_sha256"] = run(inside("sha256sum", app, fixture, "/build/release/parrot-node",
                                             harness, "/workspace/tools/migrate_inbox_cohort.py")).decode().splitlines()
        report["image"] = run(remote("docker", "inspect", "--format", "{{.Image}}", name)).decode().strip()
        log = stack.enter_context(tempfile.TemporaryFile())
        test = subprocess.Popen(inside("env", "PARROT_COHORT_RUNNER="+app, "PARROT_CROSS_HOST_EXCHANGE=/exchange",
            fixture, "--exact", "inbox_controller::elected_publish_survives_lost_authority_and_fences_late_delivery",
            "--ignored", "--nocapture"), stdout=log, stderr=log)
        stack.callback(terminate, test)

        def show_log():
            log.seek(0)
            sys.stderr.buffer.write(log.read())
            sys.stderr.flush()

        stack.callback(show_log)
        wait_file("/exchange/fixture", test)
        root = Path(run(inside("cat", "/exchange/fixture")).decode())
        require(root.parent == Path("/tmp") and root.name.startswith(".tmp"), root)
        root.mkdir(mode=0o700)
        stack.callback(shutil.rmtree, root)
        for basename in ("controller-a.test.toml", "controller-a.test.pem", "controller-a.test.key",
                         "ca.pem", "plan.json"):
            (root / basename).write_bytes(run(inside("cat", str(root / basename))))
        config = root / "controller-a.test.toml"
        voters = re.findall(r"tcp://([^@]+)@127\.0\.0\.1:(\d+)", config.read_text())
        ports = [int(port) for _, port in voters]
        require(len(set(ports)) == len(ports) == 3, ports)
        wrapper = root / "test-runner"
        # The plan is identical on both machines, including its digest. The
        # Mac-side participant runner relays each argv and stdin into Linux.
        wrapper.write_text("#!/usr/bin/env python3\nimport os, shlex, sys\n"
            + "ssh = " + repr(ssh) + "\ncmd = " + repr(["docker","exec","-i",name,"env","CANDIDATE=primary",
                "ELECTION_ROOT="+str(root),"ELECTION_APP="+app,str(wrapper)]) +
            "\nos.execvp('ssh', [*ssh, shlex.join(cmd + sys.argv[1:])])\n")
        wrapper.chmod(0o700)
        authority = root / "primary-authority"
        authority.write_text("#!/bin/sh\necho \"$$\" > authority.pid\nexec " + shlex.quote(str(args.local)) + ' "$@"\n')
        authority.chmod(0o700)
        with closing(VoterLinks(ports, remote)) as links:
            primary = subprocess.Popen([sys.executable, str(coordinator), "publish", "--plan", str(root/"plan.json"),
                "--directory-group", "singleton-process", "--election-name", "cutover",
                "--authority-runner", str(authority), "--controller-config", str(config)],
                cwd=root, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, start_new_session=True)
            stack.callback(stop, primary)
            wait_file("/exchange/disconnect", test)
            require(primary.poll() is None, "primary exited before partition")
        report["closed_live_voter_connections"] = links.live_at_close
        require(links.live_at_close, "no established voter connection to interrupt")
        for port in ports:
            with socket.socket() as probe:
                probe.settimeout(1)
                require(probe.connect_ex(("127.0.0.1", port)) != 0, f"voter route still reachable: {port}")
        report["disconnected_voter_ports"] = ports
        run(inside("touch", "/exchange/disconnected"))
        wait_file("/exchange/backup-claimed", test)
        require(primary.poll() is None, "the in-flight participant request was lost")
        # Keep the old participant request blocked and its authority stdin
        # open. Restoring the network must not restart that session's election.
        tls = ssl.create_default_context(cafile=str(root/"ca.pem"))
        tls.load_cert_chain(str(root/"controller-a.test.pem"), str(root/"controller-a.test.key"))
        probes = set()
        with closing(VoterLinks(ports, remote)) as healed:
            for voter, port in voters:
                with socket.create_connection(("127.0.0.1", int(port)), timeout=5) as client:
                    probes.add(client.getsockname())
                    with tls.wrap_socket(client, server_hostname=voter) as connection:
                        require(connection.getpeercert(), voter)
            report["tls_restored_voters"] = [voter for voter, _ in voters]
            time.sleep(5)
            pid = str(int((root / "authority.pid").read_text()))
            status = subprocess.run(["ps", "-p", pid, "-o", "stat="], capture_output=True, text=True)
            exited = status.returncode == 1 and not status.stdout.strip() or status.stdout.strip().startswith("Z")
            run(inside("touch", "/exchange/reconnected"))
            out, err = primary.communicate(timeout=40)
        reconnects = sum(address not in probes for _, _, _, address in healed.streams)
        require(reconnects == 0, f"idle former controller opened {reconnects} voter connections after recovery")
        report["voter_reconnections_after_lease_loss"] = reconnects
        require(exited and "cohort leadership lost" in err, "old authority did not exit on lease loss with its input still open")
        report["idle_authority_exited"] = True
        receive("/exchange/primary-result.json", json.dumps([primary.returncode, out, err]).encode())
        require(primary.returncode and "stale or missing inbox controller" in err, err)
        report["stale_request_rejected"] = True
        require(test.wait(timeout=45) == 0, "Linux business assertions failed")
        log.seek(0)
        result = log.read().decode()
        epochs = re.search(r"controller epochs (\d+) -> (\d+)", result)
        require(epochs and int(epochs[2]) > int(epochs[1]), result)
        report["epochs"] = list(map(int, epochs.groups()))
        report["business"] = [line for line in result.splitlines() if " business value " in line]
        require(len(report["business"]) == 2, result)
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ("host", "control", "build", "source", "fixture", "image"):
        parser.add_argument("--"+option, required=True)
    parser.add_argument("--port", type=int, default=22)
    parser.add_argument("--local", type=lambda s: Path(s).resolve(strict=True), required=True)
    print(json.dumps(exercise(parser.parse_args()), indent=2))
