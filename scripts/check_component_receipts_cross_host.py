# SPDX-License-Identifier: AGPL-3.0-only
"""Run the component receipt integration fixture against a separate Linux host."""
import argparse
import contextlib
import hashlib
import json
import os
from pathlib import Path
import platform
import shlex
import socket
import subprocess as sp
import sys
import tempfile
import time
import uuid


RECOVERY = ("three original calls completed once; ASK and TELL receipts recovered; "
            "replacement generation remained unknown")


def check_case(name, code, output):
    sys.stderr.buffer.write(output)
    lines = output.decode(errors="replace").splitlines()
    if code != 0:
        raise RuntimeError(f"{name}: test process exited with {code}")
    sp.run([sys.executable, Path(__file__).with_name("require_libtest_cases.py"), "--exact", name],
           input=output, stdout=sp.DEVNULL, check=True)
    if name == "physical_source" and RECOVERY not in lines:
        raise RuntimeError(f"{name}: missing receipt recovery assertion")


def run(args, **kw):
    return sp.run(args, check=True, timeout=60, capture_output=True, **kw).stdout


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
    proc.wait(timeout=10)


def exercise(a, work):
    def openssl(*args):
        run(["openssl", *args], cwd=work)

    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
            "-keyout", "ca.key", "-out", "ca.pem", "-subj", "/CN=Parrot fixture CA",
            "-addext", "basicConstraints=critical,CA:TRUE")
    for name in ("target.test", "source.test", "client.test"):
        openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-keyout",
                name+".key", "-out", "node.csr", "-subj", "/CN="+name)
        (work/"node.ext").write_text("basicConstraints=CA:FALSE\nsubjectAltName=DNS:"+name+
                                   "\nextendedKeyUsage=serverAuth,clientAuth\n")
        openssl("x509", "-req", "-days", "1", "-in", "node.csr", "-CA", "ca.pem",
                "-CAkey", "ca.key", "-CAcreateserial", "-extfile", "node.ext", "-out", name+".crt")
    mux = str(work/"mux")
    ssh = ["ssh", "-T", "-o", "BatchMode=yes", "-S", mux, "-p", str(a.port)]
    if a.identity:
        ssh.extend(["-i", a.identity, "-o", "IdentitiesOnly=yes"])
    def remote(*command):
        return [*ssh, "--", a.host, shlex.join(command)]

    container = "parrot-receipt-" + uuid.uuid4().hex
    def inside(*args):
        return remote("docker", "exec", "-i", container, *args)

    with contextlib.ExitStack() as stack:
        master = sp.Popen([*ssh, "-M", "-N", "--", a.host])
        stack.callback(stop, master)
        for _ in range(100):
            if Path(mux).is_socket():
                break
            if master.poll() is not None:
                raise RuntimeError("SSH master exited before the control socket was ready")
            time.sleep(.1)
        else:
            raise TimeoutError("SSH control socket did not become ready")
        run(remote("docker", "run", "--rm", "-d", "--network", "host",
                   "--name", container, "--read-only", "--tmpfs", "/exchange:mode=0700",
                   "-v", a.linux_binary+":/test:ro", "--entrypoint", "sleep", a.image, "120"))
        stack.callback(run, remote("docker", "rm", "-f", container))
        for file in ("target.test.key", "target.test.crt", "ca.pem"):
            run(inside("sh", "-ec", "umask 077; cat > /exchange/"+file), input=(work/file).read_bytes())
        target_log = stack.enter_context(tempfile.TemporaryFile())
        flags = ["--ignored", "--exact", "--format=terse", "--nocapture", "--show-output"]
        target = sp.Popen(inside("env", "PARROT_RECEIPT_EXCHANGE=/exchange",
                                 "/test", *flags, "physical_target"),
                          stdout=target_log, stderr=sp.STDOUT)
        stack.callback(stop, target)
        for _ in range(100):
            addr = sp.run(inside("cat", "/exchange/address"), capture_output=True, timeout=5)
            if addr.returncode == 0:
                break
            if target.poll() is not None:
                target_log.seek(0)
                sys.stderr.buffer.write(target_log.read())
                raise RuntimeError("Linux target exited before listening")
            time.sleep(.1)
        addr.check_returncode()
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            local = sock.getsockname()[1]
        endpoint = "127.0.0.1:"+str(local)
        host, port = addr.stdout.decode().strip().rsplit(":", 1)
        if host != "127.0.0.1" or not 0 < int(port) < 65536:
            raise ValueError("invalid Linux test listener address")
        run([*ssh, "-O", "forward", "-L", f"{endpoint}:{host}:{port}", "--", a.host])
        env = dict(os.environ, PARROT_RECEIPT_EXCHANGE=str(work), PARROT_RECEIPT_TARGET=endpoint)
        source = sp.run([a.local_binary, *flags, "physical_source"],
                        env=env, timeout=55, stdout=sp.PIPE, stderr=sp.STDOUT)
        run(inside("touch", "/exchange/done"))
        target.wait(timeout=8)
        target_log.seek(0)
        check_case("physical_target", target.returncode, target_log.read())
        check_case("physical_source", source.returncode, source.stdout)
        return dict(passed=True, target=run(remote("uname","-snm")).decode().strip(),
                              source=platform.system()+" "+platform.machine(),
                              cases={"physical_target": target.returncode, "physical_source": source.returncode},
                              target_sha256=run(inside("sha256sum","/test")).decode().split()[0],
                              source_sha256=hashlib.sha256(Path(a.local_binary).read_bytes()).hexdigest(),
                              transport="mTLS/TCP over SSH")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("host","local-binary","linux-binary","image"):
        parser.add_argument("--"+name, required=True)
    parser.add_argument("--identity")
    parser.add_argument("--port", type=int, default=22)
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="parrot-receipt-") as path:
        print(json.dumps(exercise(parser.parse_args(), Path(path)), indent=2))
