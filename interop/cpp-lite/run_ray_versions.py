# SPDX-License-Identifier: AGPL-3.0-only
"""Exercise a selected C ABI against a live Ray gateway and deployed WebSearch worker."""
import argparse
import asyncio
from concurrent.futures import ThreadPoolExecutor
import ctypes as c
from pathlib import Path
import struct
import sys
import unittest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "interop/python"))
from parrot_protocol import admin_v2, wire
from parrot_protocol.loopback_client import exchange


def admin(port, operation, **fields):
    body = admin_v2.encode_admin_cmd_v2(dict(kind=operation, req_id=2, **fields))
    request = wire.Frame(wire.FT_SYSTEM_EVENT, 2, "", "", body)
    frame = asyncio.run(asyncio.wait_for(exchange(port, request, node_id="cpp-ray-admin"), 30))
    if frame.ft != wire.FT_SYSTEM_EVENT:
        raise RuntimeError(f"unexpected admin frame {frame.ft}")
    return admin_v2.decode_admin_reply_v2(frame.payload)


class TokenizerContract(unittest.TestCase):
    def setUp(self):
        self.lib = c.CDLL(str(options.library.resolve(strict=True)))
        self.lib.pl_connect.argtypes = [c.c_char_p] * 3
        self.lib.pl_ask.argtypes = [c.c_char_p, c.c_char_p, c.c_void_p, c.c_size_t,
                                    c.POINTER(c.c_void_p), c.POINTER(c.c_size_t), c.c_int]
        self.lib.pl_free.argtypes = [c.c_void_p]
        self.lib.pl_free.restype = None
        self.lib.pl_close.argtypes = []
        self.lib.pl_close.restype = None
        self.completion = getattr(self.lib, "pl_tell_with_ack", None)
        self.assertEqual(self.completion is not None, options.client == "current")
        if self.completion:
            self.completion.argtypes = [c.c_char_p, c.c_char_p, c.c_void_p, c.c_size_t, c.c_int]
        component = dict(name="cpp-index", version="1", instances=dict(kind="singleton"),
                         artifact=dict(kind="pymodule", module="tokenizer",
                                       uri=options.component.resolve(strict=True).as_uri()))
        reply = admin(options.port, "deploy", component=component)
        self.assertEqual(reply, dict(kind="deployed", req_id=2, instances=["/user/cpp-index"]))
        self.addCleanup(self.stop_component)
        self.addCleanup(self.lib.pl_close)
        self.connect()

    def connect(self):
        url = f"tcp://127.0.0.1:{options.port}".encode()
        self.assertEqual(self.lib.pl_connect(url, b"cpp-index-client", None), 0)

    def stop_component(self):
        self.assertEqual(admin(options.port, "stop", path_prefix="/user/cpp-index")["kind"], "stopped")

    def ask(self, method, data=b"", expected_rc=0):
        out, size = c.c_void_p(), c.c_size_t()
        rc = self.lib.pl_ask(b"/user/cpp-index", method, data, len(data),
                             c.byref(out), c.byref(size), 10000)
        try:
            self.assertEqual(rc, expected_rc, method)
            if rc:
                self.assertEqual((out.value, size.value), (None, 0))
                return
            self.assertTrue(out.value or not size.value)
            return c.string_at(out, size.value)
        finally:
            self.lib.pl_free(out)

    def stats(self):
        return struct.unpack("<IQ", self.ask(b"bin:ws/IndexStats"))

    def test_replacements_and_receipts(self):
        tokenize = b"bin:ws/Tokenize"

        def put(doc, word):
            text = word + b" " + word
            data = struct.pack("<IQI", 1, doc, len(text)) + text
            expected = struct.pack("<II", 1, len(word)) + word + struct.pack("<QI", doc, 2)
            self.assertEqual(self.ask(tokenize, data), expected)

        self.assertEqual(self.stats(), (0, 0))
        with ThreadPoolExecutor(max_workers=8) as pool:
            jobs = [pool.submit(put, i, b"term" + bytes([97+i])) for i in range(8)]
            for job in jobs:
                job.result()
        self.assertEqual(self.stats(), (8, 8))
        for i in range(8):
            put(i, b"shared")
        self.ask(b"bin:ws/Unavailable", expected_rc=-112 if options.peer == "old" else -106)
        self.lib.pl_close()
        self.connect()
        self.assertEqual(self.stats(), (1, 8))
        if self.completion:
            if options.peer == "current":
                self.assertEqual(self.completion(b"/user/cpp-index", b"bin:ws/Unavailable", b"", 0, 10000), -106)
            clear = struct.pack("<IQI", 1, 0, 0)
            rc = self.completion(b"/user/cpp-index", tokenize, clear, len(clear), 10000)
            self.assertEqual(rc, 0 if options.peer == "current" else -104)
            self.assertEqual(self.stats(), (1, 7 if options.peer == "current" else 8))
        for i in range(8):
            self.assertEqual(self.ask(tokenize, struct.pack("<IQI", 1, i, 0)), bytes(4))
        self.assertEqual(self.stats(), (0, 0))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("library", type=Path)
    parser.add_argument("port", type=int)
    parser.add_argument("--component", type=Path, default=ROOT / "apps/websearch/python")
    parser.add_argument("--client", choices=("old", "current"), default="current")
    parser.add_argument("--peer", choices=("old", "current"), default="current")
    options = parser.parse_args()
    unittest.main(argv=[sys.argv[0]], verbosity=2)
