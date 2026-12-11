"""Exercise the C ABI against a real authenticated Rust node."""
import argparse
import concurrent.futures
import ctypes as c
import json
import os
from pathlib import Path
import resource
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import uuid
from unittest import mock
from test_interop_cli import frame, receive
from test_transport import frame as wire_frame, receive as read_body, tlv


def openssl(directory, *args):
    subprocess.run(["openssl", *args], cwd=directory, check=True, capture_output=True, timeout=10)


def issue(directory, name, san=None, role=None):
    target = directory / name
    target.mkdir()
    openssl(target, "req", "-new", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
            "-nodes", "-subj", "/CN=" + name + ("/OU=parrot-role:" + role if role else ""),
            "-keyout", "key.pem", "-out", "request.pem")
    (target / "extensions").write_text("subjectAltName=DNS:" + (san or name) + "\n")
    openssl(target, "x509", "-req", "-in", "request.pem", "-CA", "../ca.pem",
            "-CAkey", "../root.key", "-CAcreateserial", "-days", "1",
            "-extfile", "extensions", "-out", "cert.pem")
    (target / "ca.pem").write_bytes((directory / "ca.pem").read_bytes())
    return target


def large_kv(lib, url, credentials, lanes=8, rounds=None, min_active=0, report=False, seconds=None):
    """Overwrite a fixed working set, reconnect and check every exact-boundary value."""
    path = b"/user/kv"
    put = b"bin:deploy::NPut#v1"
    get = b"bin:deploy::NGet#v1"
    name = b"reader.test"
    alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
    if not 1 <= lanes <= len(alphabet) or not 0 <= min_active <= lanes:
        raise ValueError("expected 1..64 lanes and 0..lanes minimum active calls")
    if rounds is None and seconds is None:
        rounds = 1
    if rounds is not None and (rounds < 1 or seconds is not None):
        raise ValueError("specify positive rounds or a duration")
    if seconds is not None and seconds < 1:
        raise ValueError("duration must be at least one second")
    prefix = uuid.uuid4().hex.encode()
    # The small bincode string length fits in one byte. The large string uses
    # marker 252 and a little-endian u32. Both are included in the frame body.
    def record(lane, epoch):
        key = prefix + alphabet[lane:lane+1]
        field = bytes([len(key)]) + key
        n = (1 << 20) - 28 - len(path + put) - 4 - len(name + b"/lite") - len(field) - 5
        pattern = f"{lane}:{epoch}|".encode()
        value = (pattern * (n // len(pattern) + 1))[:n]
        return field, value

    def string(value):
        return b"\xfc" + struct.pack("<I", len(value)) + value

    def ask(method, payload, expected, expected_rc=0):
        out, size = c.c_void_p(), c.c_size_t()
        rc = lib.pl_ask(path, method, payload, len(payload), c.byref(out), c.byref(size), 20000)
        try:
            if rc != expected_rc:
                raise AssertionError(f"{method!r}: rc={rc}, expected={expected_rc}")
            if rc:
                if out.value or size.value:
                    raise AssertionError("rejected write returned output")
            elif not out.value or size.value != len(expected) or c.string_at(out, size.value) != expected:
                raise AssertionError(f"{method!r}: KV reply mismatch, length={size.value}")
        finally:
            lib.pl_free(out)

    def pending():
        active, limit = c.c_size_t(), c.c_size_t()
        if lib.pl_pending_status(c.byref(active), c.byref(limit)) or limit.value != lanes:
            raise AssertionError("pending status or limit mismatch")
        return active.value

    def connect():
        rc = lib.pl_connect_mtls(url, name, b"server.test", os.fsencode(credentials))
        if rc or lib.pl_set_pending_limit(lanes):
            raise AssertionError(f"mTLS connection or pending limit failed, connect rc={rc}")

    def memory():
        peak = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
        # macOS reports ru_maxrss in bytes. ps reports resident KiB on both platforms.
        rss = int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(os.getpid())]))
        return dict(rss_kib=rss, peak_kib=peak // 1024 if sys.platform == "darwin" else peak)

    def write(lane, epoch, barrier):
        key, value = record(lane, epoch)
        payload = key + string(value)
        expected = b"\x01" + string(value)
        barrier.wait(timeout=20)
        ask(put, payload, expected)

    def reject(lane, epoch):
        key, value = record(lane, epoch)
        ask(put, key + string(b"!" + value), None, expected_rc=-1)

    def read(lane, epoch):
        key, value = record(lane, epoch)
        ask(get, key, b"\x01" + string(value))

    if report:
        print("KV-CLIENT", json.dumps(dict(stage="start", **memory())), flush=True)
    start = time.monotonic()
    epoch = 0
    try:
        with concurrent.futures.ThreadPoolExecutor(max_workers=lanes) as pool:
            while rounds is None or epoch < rounds:
                connect()
                if epoch == 0:
                    for lane in range(lanes):
                        key, _ = record(lane, epoch)
                        ask(get, key, b"\x00")
                barrier = threading.Barrier(lanes)
                writes = [pool.submit(write, lane, epoch, barrier) for lane in range(lanes)]
                high = 0
                remaining = set(writes)
                while remaining:
                    high = max(high, pending())
                    _, remaining = concurrent.futures.wait(remaining, timeout=.002)
                for future in writes:
                    future.result()
                if high < min_active or pending():
                    raise AssertionError(f"write concurrency peak={high}, required={min_active}, active={pending()}")
                list(pool.map(reject, range(lanes), [epoch] * lanes))
                if pending():
                    raise AssertionError("pending call after rejected writes")
                lib.pl_close()
                connect()
                list(pool.map(read, range(lanes), [epoch] * lanes))
                if pending():
                    raise AssertionError("pending call after reconnect reads")
                lib.pl_close()
                elapsed = time.monotonic() - start
                if report:
                    print("KV-CLIENT", json.dumps(dict(round=epoch+1, write_peak_active=high,
                          elapsed_s=round(elapsed, 3), **memory())), flush=True)
                epoch += 1
                if seconds is not None and elapsed >= seconds:
                    break
    finally:
        lib.pl_close()
    print(f"CABI-MTLS-KV PASS lanes={lanes} rounds={epoch} body_bytes={1 << 20} "
          f"value_bytes={len(record(0,0)[1])} writes={lanes*epoch} "
          f"oversize_rejected={lanes*epoch} reconnect_reads={lanes*epoch} "
          f"elapsed_s={time.monotonic()-start:.3f}", flush=True)


class MutualTls(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        openssl(self.root, "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
                "-nodes", "-subj", "/CN=Test Root", "-days", "1", "-addext",
                "basicConstraints=critical,CA:TRUE", "-keyout", "root.key", "-out", "ca.pem")
        server = issue(self.root, "server.test")
        self.reader = issue(self.root, "reader.test")
        self.guest = issue(self.root, "guest.test")
        config = self.root / "node.toml"
        config.write_text(
            '[remote.node]\nnode_id="server.test"\nbind="127.0.0.1:0"\n'
            '[remote.codec]\nextra_caps=2\n[remote.security]\nmode="mtls"\n' +
            ''.join(k + '=' + json.dumps(str(server / f)) + '\n' for k, f in [
                ('ca_path', 'ca.pem'), ('cert_path', 'cert.pem'), ('key_path', 'key.pem')]) +
            '[remote.security.actor_acl]\n"/user/echo"=["reader.test"]\n"/user/counter"=["reader.test"]\n'
            '"/user/kv"=["reader.test"]\n')
        ready = self.root / "ready"
        env = {k: v for k, v in os.environ.items() if not k.startswith("PARROT_")}
        env.update(PARROT_CONFIG=str(config), PARROT_READY_FILE=str(ready), PARROT_ACTORS="echo,counter,kv")
        self.node = subprocess.Popen([NODE], cwd=self.root, env=env)
        self.addCleanup(self.stop_node)
        self.addCleanup(LIB.pl_close)
        until = time.monotonic() + 8
        while not ready.exists():
            self.assertIsNone(self.node.poll(), "Rust node exited before readiness")
            self.assertLess(time.monotonic(), until, "Rust node readiness deadline")
            time.sleep(.02)
        self.url = ("tcp://" + ready.read_text().strip()).encode()

    def stop_node(self):
        if self.node.poll() is None:
            self.node.terminate()
            try:
                self.node.wait(5)
            except subprocess.TimeoutExpired:
                self.node.kill()
                self.node.wait()
                self.fail("node failed graceful shutdown")

    def connect(self, name="reader.test", peer="server.test", directory=None, url=None):
        return LIB.pl_connect_mtls(url or self.url, name.encode(), peer.encode(),
                                   os.fsencode(directory or self.reader))

    def ask(self, value, expected=0):
        data = bytes([value])  # standard bincode u64 below 251
        out, size = c.c_void_p(), c.c_size_t()
        rc = LIB.pl_ask(b"/user/echo", b"bin:deploy::NEcho#v1", data, 1,
                        c.byref(out), c.byref(size), 3000)
        try:
            self.assertEqual(rc, expected)
            if expected == 0:
                self.assertEqual(c.string_at(out, size.value), data)
            else:
                self.assertIsNone(out.value)
                self.assertEqual(size.value, 0)
        finally:
            LIB.pl_free(out)

    def test_large_kv_after_reconnect(self):
        large_kv(LIB, self.url, self.reader)

    def test_duration_includes_a_completed_round_at_the_deadline(self):
        clock = mock.Mock()
        clock.monotonic.return_value = 0.0
        completed = []

        def observe(label, *args, **kwargs):
            if label == "KV-CLIENT":
                row = json.loads(args[0])
                if "round" in row:
                    completed.append(row["elapsed_s"])
                    self.assertLessEqual(len(completed), 2)
                    # The clock crosses the deadline while reporting round one.
                    clock.monotonic.return_value = 1.0

        with mock.patch(__name__ + ".time", clock), mock.patch(__name__ + ".print", observe, create=True):
            large_kv(LIB, self.url, self.reader, lanes=1, seconds=1, report=True)
        self.assertEqual(completed, [0.0, 1.0])

    def test_explicit_bin_uses_authenticated_peer(self):
        credentials = os.fsencode(self.reader)
        self.assertNotEqual(LIB.pl_connect_with_codec(self.url, b"reader.test", b"other.test", credentials, 1), 0)
        self.assertEqual(LIB.pl_connect_with_codec(self.url, b"reader.test", b"server.test", credentials, 1), 0)
        self.ask(37)

    def test_echo_permissions_and_replacement(self):
        self.assertEqual(self.connect(), 0)
        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            list(pool.map(self.ask, range(32)))
        self.assertEqual(self.connect(directory=self.root / "missing"), -1)
        self.ask(33)
        self.assertEqual(self.connect("guest.test", directory=self.guest), 0)
        self.ask(1, -113)
        self.assertNotEqual(self.connect(directory=self.guest), 0)
        self.assertNotEqual(self.connect(peer="other.test"), 0)
        self.assertNotEqual(LIB.pl_connect(self.url, b"reader.test", os.fsencode(self.reader)), 0)
        self.assertEqual(self.connect(), 0)
        self.ask(41)

    def test_close_cancels_tls_handshake(self):
        with socket.socket() as listener, concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            listener.bind(("127.0.0.1", 0))
            listener.listen()
            listener.settimeout(3)
            url = f"tcp://127.0.0.1:{listener.getsockname()[1]}".encode()
            result = pool.submit(self.connect, url=url)
            with listener.accept()[0] as peer:
                peer.settimeout(2)
                self.assertEqual(peer.recv(1), b'\x16')  # first TLS handshake record
                LIB.pl_close()
                self.assertNotEqual(result.result(timeout=2), 0)
                while peer.recv(8192):
                    pass
        self.assertEqual(self.connect(), 0)
        self.ask(42)

    def test_close_and_replacement_during_tls_startup(self):
        source = Path(__file__).resolve().parent
        libraries = Path(LIB._name).parent
        probe = self.root / "tls-admission"
        subprocess.run([os.environ.get("CXX", "c++"), "-std=c++17", "-pthread", "-O2",
                        "-DPL_WITH_MTLS", str(source / "test_tls_admission.cpp"),
                        str(source / "parrot_poll.cpp"), "-L", str(libraries),
                        f"-Wl,-rpath,{libraries}", "-lparrot_cpp_tls", "-o", str(probe)],
                       check=True, timeout=90)
        for phase in ("credentials", "bridge"):
            for action in ("close", "replace", "invalid"):
                with self.subTest(phase=phase, action=action):
                    subprocess.run([probe, self.url, self.reader, phase, action],
                                   check=True, timeout=20)
        subprocess.run([probe, self.url, self.reader, "bridge", "write-shutdown"],
                       check=True, timeout=20)

    def test_completed_counter_effect_and_permission(self):
        def add(n):
            return LIB.pl_tell_with_ack(b"/user/counter", b"bin:deploy::NInc#v1", bytes([n]), 1, 3000)

        def total():
            out, size = c.c_void_p(), c.c_size_t()
            try:
                self.assertEqual(LIB.pl_ask(b"/user/counter", b"bin:deploy::NGetTotal#v1", None, 0,
                                            c.byref(out), c.byref(size), 3000), 0)
                self.assertEqual(size.value, 1)
                return c.string_at(out, size.value)[0]
            finally:
                LIB.pl_free(out)

        self.assertEqual(self.connect(), 0)
        def attempt(token, n):
            return LIB.pl_tell_with_ack_cancelable(b"/user/counter", b"bin:deploy::NInc#v1",
                                                  bytes([n]), 1, 3000, token)

        token = LIB.pl_cancel_new()
        self.assertTrue(token)
        try:
            LIB.pl_cancel_request(token)
            self.assertEqual(attempt(token, 19), -6)
            self.assertEqual(total(), 0)
        finally:
            LIB.pl_cancel_free(token)
        token = LIB.pl_cancel_new()
        self.assertTrue(token)
        try:
            self.assertEqual(attempt(token, 7), 0)
            self.assertEqual(attempt(token, 19), -1)
        finally:
            LIB.pl_cancel_free(token)
        self.assertEqual(total(), 7)
        self.assertEqual(self.connect("guest.test", directory=self.guest), 0)
        self.assertEqual(add(13), -113)
        self.assertEqual(self.connect(), 0)
        self.assertEqual(add(3), 0)
        self.assertEqual(total(), 10)

    def test_completion_capabilities_and_exact_receipts(self):
        key = b"parrot:completion#v1"
        replies = [(b"other", b"", -112), (key, b"x", -112), (key, b"", 0)]

        def peer(listener, supports):
            sock, _ = listener.accept()
            with sock:
                sock.settimeout(4)
                self.assertEqual(read_body(sock)[1], 1)
                caps = 2 | (256 if supports else 0)
                body = tlv(1,b"peer") + tlv(4,struct.pack("<I",caps)) + tlv(5,struct.pack("<I",65536)) + tlv(6,b"\0") + tlv(9,b"pb")
                sock.sendall(wire_frame(2, body))
                if not supports:
                    self.assertEqual(sock.recv(1), b"")
                    return
                for reply_key, payload, _ in replies:
                    request = read_body(sock)
                    self.assertEqual(request[1:4], b"\x13\x10\x00")
                    cid, = struct.unpack_from("<Q",request,4)
                    sock.sendall(wire_frame(0x11,payload,key=reply_key,cid=cid))
                # No local completion handler is installed on this new connection.
                sock.sendall(wire_frame(0x13, b"x", path=b"/worker", key=b"k", flags=16, cid=91))
                reply = read_body(sock)
                self.assertEqual((reply[1],struct.unpack_from("<Q",reply,4)[0],reply[-4:]), (0x12,91,b"\x04\0\0\0"))

        for supports in (False, True):
            with self.subTest(supports=supports), socket.socket() as listener, concurrent.futures.ThreadPoolExecutor(1) as pool:
                listener.bind(("127.0.0.1",0))
                listener.listen()
                listener.settimeout(4)
                job = pool.submit(peer, listener, supports)
                try:
                    url = f"tcp://127.0.0.1:{listener.getsockname()[1]}".encode()
                    self.assertEqual(LIB.pl_connect(url,b"client",None),0)
                    for expected in ([rc for _,_,rc in replies] if supports else [-104]):
                        self.assertEqual(LIB.pl_tell_with_ack(b"/x",b"k",b"x",1,3000), expected)
                    if supports:
                        LIB.pl_poll(1000)
                finally:
                    LIB.pl_close()
                job.result(timeout=4)

    def test_certificate_and_wire_identity(self):
        def tlv(tag, value):
            return bytes([tag]) + struct.pack("<H", len(value)) + value

        def serve(listener, credential, ack, role, expect_hello):
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            context.load_cert_chain(credential / "cert.pem", credential / "key.pem")
            context.load_verify_locations(credential / "ca.pem")
            context.verify_mode = ssl.CERT_REQUIRED
            raw, _ = listener.accept()
            with raw:
                raw.settimeout(3)
                try:
                    with context.wrap_socket(raw, server_side=True) as secure:
                        if not expect_hello:
                            return bool(secure.recv(1))
                        self.assertEqual(receive(secure)[0], 1)
                        body = (tlv(1, ack.encode()) + tlv(4, struct.pack("<I", 2))
                                + tlv(5, struct.pack("<I", 65536)) + tlv(6, bytes([role])) + tlv(9, b'pb'))
                        secure.sendall(frame(2, body))
                        return True
                except (ssl.SSLError, EOFError, ConnectionResetError, BrokenPipeError):
                    if expect_hello:
                        raise
                    return False

        alternate = issue(self.root, "different.test", "alias.test")
        hub = issue(self.root, "hub.test", role="hub")
        for credential, peer, ack, role, saw_hello, expected in [
            (self.guest, "guest.test", "guest.test", 0, True, 0),
            (self.guest, "guest.test", "other.test", 0, True, -4),
            (self.guest, "guest.test", "guest.test", 1, True, -4),
            (hub, "hub.test", "hub.test", 1, True, 0),
            (hub, "hub.test", "hub.test", 2, True, -4),
            (alternate, "alias.test", "alias.test", 0, False, -2),
            (alternate, "different.test", "different.test", 0, False, -2),
        ]:
            with self.subTest(peer=peer, ack=ack), socket.socket() as listener, \
                    concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
                listener.bind(("127.0.0.1", 0))
                listener.listen()
                listener.settimeout(4)
                receipt = pool.submit(serve, listener, credential, ack, role, saw_hello)
                url = f"tcp://127.0.0.1:{listener.getsockname()[1]}".encode()
                self.assertEqual(self.connect(peer=peer, url=url), expected)
                self.assertEqual(receipt.result(timeout=4), saw_hello)
                LIB.pl_close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("library", type=Path)
    target = parser.add_mutually_exclusive_group(required=True)
    target.add_argument("node", nargs="?", type=Path)
    target.add_argument("--remote-kv", nargs=2, metavar=("URL", "READER_CERT_DIR"))
    parser.add_argument("--kv-lanes", type=int, default=8)
    length = parser.add_mutually_exclusive_group()
    length.add_argument("--kv-rounds", type=int)
    length.add_argument("--kv-seconds", type=int, help="run full rounds until at least this many seconds elapse")
    parser.add_argument("--kv-min-active", type=int, default=0,
                        help="minimum sampled simultaneous full writes in every remote round")
    args = parser.parse_args()
    LIB = c.CDLL(str(args.library.resolve(strict=True)))
    LIB.pl_connect.argtypes = [c.c_char_p] * 3
    LIB.pl_connect_mtls.argtypes = [c.c_char_p] * 4
    LIB.pl_connect_with_codec.argtypes = [c.c_char_p] * 4 + [c.c_uint32]
    LIB.pl_ask.argtypes = [c.c_char_p, c.c_char_p, c.c_void_p, c.c_size_t,
                           c.POINTER(c.c_void_p), c.POINTER(c.c_size_t), c.c_int]
    LIB.pl_free.argtypes = [c.c_void_p]
    LIB.pl_tell_with_ack.argtypes = [c.c_char_p, c.c_char_p, c.c_void_p, c.c_size_t, c.c_int]
    LIB.pl_cancel_new.argtypes = []
    LIB.pl_cancel_new.restype = c.c_void_p
    LIB.pl_cancel_request.argtypes = LIB.pl_cancel_free.argtypes = [c.c_void_p]
    LIB.pl_cancel_request.restype = LIB.pl_cancel_free.restype = None
    LIB.pl_tell_with_ack_cancelable.argtypes = LIB.pl_tell_with_ack.argtypes + [c.c_void_p]
    LIB.pl_free.restype = LIB.pl_close.restype = None
    LIB.pl_set_pending_limit.argtypes = [c.c_size_t]
    LIB.pl_pending_status.argtypes = [c.POINTER(c.c_size_t)] * 2
    if args.remote_kv:
        url, credentials = args.remote_kv
        large_kv(LIB, url.encode(), credentials, args.kv_lanes, args.kv_rounds, args.kv_min_active,
                 report=True, seconds=args.kv_seconds)
    else:
        NODE = args.node.resolve(strict=True)
        unittest.main(argv=[sys.argv[0]], verbosity=2)
