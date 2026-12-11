# SPDX-License-Identifier: AGPL-3.0-only
from collections import Counter
import asyncio
from contextlib import AsyncExitStack, redirect_stdout
from io import StringIO
from ipaddress import ip_address
import os
import json
from pathlib import Path
import socket
import struct
import subprocess
import tempfile
import threading
import time
from types import SimpleNamespace
import unittest
from unittest.mock import AsyncMock, patch

from compose_mesh import check_bridge_capacity, check_data, service_addresses
from full_cluster import connected_pairs, create_ca, profile
from hub_mesh import KvConnection, verify_writes, wait_pairs
from sessions import HealthcheckCapture, verify
from parrot_protocol.admin_v2 import put_str, put_varint
from parrot_protocol import wire
from swim_recovery import MembershipObservations, MembershipSilence, first_readback, healed_star_digests, record_digest


class CertificateTests(unittest.TestCase):
    def test_folded_identity_supports_strict_tls_in_both_roles(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            create_ca(root)
            profile(root, "strict-hub", 11, True)
            verify = ["openssl", "verify", "-x509_strict", "-CAfile", str(root / "ca.pem")]
            cert = str(root / "strict-hub/cert.pem")
            # A node can reconnect in either role after a 72-hour run and setup.
            after_soak = int(time.time()) + 73 * 3600
            for when in ([], ["-attime", str(after_soak)]):
                for purpose in ("sslclient", "sslserver"):
                    with self.subTest(when=when, purpose=purpose):
                        result = subprocess.run(
                            [*verify, *when, "-purpose", purpose, "-verify_hostname", "strict-hub", cert],
                            capture_output=True, text=True)
                        self.assertEqual(result.returncode, 0, result.stderr)
            wrong = subprocess.run([*verify, "-verify_hostname", "other-hub", cert], capture_output=True)
            self.assertNotEqual(wrong.returncode, 0)


class MembershipSilenceTests(unittest.TestCase):
    def test_only_outbound_membership_is_silenced_and_transport_echo_requires_its_id(self):
        fault = MembershipSilence()
        for tag in range(0x10, 0x15):
            frame = wire.Frame(wire.FT_SYSTEM_EVENT, 9, "", "", bytes([tag]))
            self.assertTrue(fault.forward(frame, True))
            fault.active = True
            self.assertFalse(fault.forward(frame, True))
            self.assertTrue(fault.forward(frame, False))
            fault.active = False
        self.assertEqual(fault.dropped, Counter(range(0x10, 0x15)))
        fault.active = True
        for kind in [wire.FT_TELL, wire.FT_SYSTEM_EVENT]:
            self.assertTrue(fault.forward(wire.Frame(kind, 0, "", "", b"\x22"), True))
        self.assertTrue(fault.forward(wire.Frame(wire.FT_HEARTBEAT, 13, "", "", b""), False))
        for cid in [0, 12, 13, 13]:
            self.assertTrue(fault.forward(wire.Frame(wire.FT_HEARTBEAT_ACK, cid, "", "", b""), True))
        self.assertEqual(fault.echoes, 1)

    def test_both_live_owners_can_refute_but_neither_can_remain_dead(self):
        addresses = {"hub": "127.0.0.1:123", "leaf": "127.0.0.1:456"}
        hub = lambda version, state: record_digest("hub", addresses["hub"], version, state)
        leaf = lambda version, state: record_digest("leaf", addresses["leaf"], version, state)
        rest = 1234567
        accepted = healed_star_digests(rest ^ hub(1, 0), "hub", "leaf", addresses)
        self.assertEqual(accepted[rest ^ hub(2, 0) ^ leaf(3, 0)], (2, 3))
        for h, l in [(hub(2, 2), leaf(3, 0)), (hub(2, 0), leaf(3, 2)), (hub(2, 0), leaf(1, 0))]:
            self.assertNotIn(rest ^ h ^ l, accepted)


class ReadbackTests(unittest.IsolatedAsyncioTestCase):
    async def test_round_failure_drains_other_requests_before_returning(self):
        for during_write in (True, False):
            with self.subTest(during_write=during_write):
                started = asyncio.Event()
                retired = asyncio.Event()

                async def blocked(*args, write=False):
                    if write == during_write:
                        started.set()
                        try:
                            await asyncio.Future()
                        finally:
                            await asyncio.sleep(0)
                            retired.set()
                    return True

                async def failing(*args, write=False):
                    if write == during_write:
                        await started.wait()
                        raise RuntimeError("original failure")
                    return True

                slow = SimpleNamespace(kv=blocked)
                bad = SimpleNamespace(kv=failing)
                with self.assertRaisesRegex(RuntimeError, "^original failure$"):
                    await asyncio.wait_for(verify_writes(
                        ["a", "b"], ["x", "y"], {"a": slow, "b": bad}, {"x": slow, "y": bad}
                    ), 1)
                self.assertTrue(retired.is_set(), "a sibling still owns its observer socket")

    async def test_observer_acks_heartbeat_during_socket_inventory(self):
        loop = asyncio.get_running_loop()
        reader = asyncio.StreamReader()
        ack = threading.Event()
        heartbeat = wire.build_frame(wire.FT_HEARTBEAT, 71, "", "", b"")
        expected = wire.build_frame(wire.FT_HEARTBEAT_ACK, 71, "", "", b"")

        def write(payload):
            self.assertEqual(payload, expected)
            ack.set()

        def scan(_processes):
            loop.call_soon_threadsafe(reader.feed_data, heartbeat)
            self.assertTrue(ack.wait(2), "socket inventory blocked the heartbeat ACK")
            return Counter({("hub", "worker"): 1})

        client = KvConnection(reader, SimpleNamespace(write=write, drain=AsyncMock()), "hub")
        receiver = asyncio.create_task(client.receive())
        try:
            with patch("hub_mesh.connected_pairs", side_effect=scan):
                await wait_pairs({}, {("hub", "worker")})
        finally:
            receiver.cancel()
            await asyncio.gather(receiver, return_exceptions=True)

    async def test_matching_process_graph_first_observed_after_deadline_fails(self):
        required = {("hub", "worker")}
        with patch("hub_mesh.time") as clock:
            clock.monotonic.return_value = 10

            def late_scan(_processes):
                clock.monotonic.return_value = 41
                return Counter(required)

            with patch("hub_mesh.connected_pairs", side_effect=late_scan):
                with self.assertRaisesRegex(TimeoutError, "session inventory"):
                    await wait_pairs({}, required)

    async def test_idle_observer_acknowledges_heartbeat_before_any_ask(self):
        reader = asyncio.StreamReader()
        outgoing = asyncio.Queue()
        writer = SimpleNamespace(write=outgoing.put_nowait, drain=AsyncMock(), close=lambda: None)
        def frame(kind, cid, body=b"", type_key=""):
            return wire.build_frame(kind, cid, "", type_key, body)
        reader.feed_data(frame(wire.FT_HANDSHAKE_ACK, 0, wire.handshake_ack_body("hub")))
        async with AsyncExitStack() as stack:
            with patch("asyncio.open_connection", new=AsyncMock(return_value=(reader, writer))):
                conn = await KvConnection.connect("hub", 1, None, stack)
            await outgoing.get()  # Client handshake.
            reader.feed_data(frame(wire.FT_HEARTBEAT, 71))
            self.assertEqual(await asyncio.wait_for(outgoing.get(), 1),
                             frame(wire.FT_HEARTBEAT_ACK, 71))
            query = asyncio.create_task(conn.kv("hub", "key", "value"))
            await asyncio.wait_for(outgoing.get(), 1)
            reader.feed_data(frame(wire.FT_REPLY, 1, b"\x01" + put_str("value"), "bin:deploy::NGot#v1"))
            self.assertTrue(await asyncio.wait_for(query, 1))
            reader.feed_data(frame(wire.FT_HEARTBEAT, 72))
            self.assertEqual(await asyncio.wait_for(outgoing.get(), 1),
                             frame(wire.FT_HEARTBEAT_ACK, 72))

    async def test_incomplete_or_aliased_population_cannot_pass_a_write_round(self):
        for hubs, workers in [
            ([], []), (["a", "b"], ["x"]), (["a", "a"], ["x", "y"]),
            (["a", "b"], ["x", "x"]), (["a", "b"], ["b", "x"]),
        ]:
            with self.subTest(hubs=hubs, workers=workers):
                conn = SimpleNamespace(kv=AsyncMock(return_value=True))
                with self.assertRaisesRegex(ValueError, "distinct hub and worker"):
                    await verify_writes(hubs, workers, dict.fromkeys(hubs, conn),
                                        dict.fromkeys(workers, conn))
                conn.kv.assert_not_awaited()

    async def test_relay_loss_reports_the_observer_destination_and_write_id(self):
        reader = asyncio.StreamReader()
        sent = asyncio.Queue()
        writer = SimpleNamespace(write=sent.put_nowait, drain=AsyncMock(), close=lambda: None)
        reader.feed_data(wire.build_frame(wire.FT_HANDSHAKE_ACK, 0, "", "",
                                          wire.handshake_ack_body("entry")))
        async with AsyncExitStack() as stack:
            with patch("asyncio.open_connection", new=AsyncMock(return_value=(reader, writer))):
                conn = await KvConnection.connect("entry", 1, None, stack)
            await sent.get()
            request = asyncio.create_task(conn.kv("worker", "key", "value", write=True))
            await asyncio.wait_for(sent.get(), 1)
            payload = wire.encode_err_payload(wire.ERR_CONNECTION_LOST, "relay connection lost")
            reader.feed_data(wire.build_frame(wire.FT_REPLY_ERR, 1, "", "", payload))
            with self.assertRaisesRegex(RuntimeError, r"NPut via entry to worker \(cid=1\).*relay connection lost"):
                await asyncio.wait_for(request, 1)

    async def test_rows_of_unequal_length_cannot_silently_skip_a_compose_worker(self):
        with self.assertRaisesRegex(ValueError, "number of worker destinations"):
            await check_data(Path("."), {}, ["a", "b"], [["x"], ["y", "z"]], 2)

    async def test_old_value_cannot_confirm_an_acknowledged_but_dropped_rewrite(self):
        stored = {}
        drop = False

        class Connection:
            async def kv(self, node, key, expected, *, write=False):
                if write:
                    if not drop:
                        stored[node, key] = expected
                    return True
                return stored.get((node, key)) == expected

        hubs = ["hub-a", "hub-b"]
        workers = ["worker-a", "worker-b"]
        entries = {hub: Connection() for hub in hubs}
        direct = {worker: Connection() for worker in workers}
        with redirect_stdout(StringIO()):
            await verify_writes(hubs, workers, entries, direct)
            self.assertEqual(set(stored), {("worker-a", "hub-b"), ("worker-b", "hub-a")})
            drop = True
            with self.assertRaisesRegex(RuntimeError, "failed destination readback"):
                await verify_writes(hubs, workers, entries, direct)


    async def test_replacement_readback_retries_unreachable_with_a_new_value(self):
        with patch("swim_recovery.readback_once", side_effect=[False, True]) as probe:
            attempts = await first_readback({}, "hub", "worker", time.monotonic(), "generation")
        self.assertEqual([a["result"] for a in attempts], ["unreachable", "readback"])
        self.assertEqual([call.args[-1] for call in probe.await_args_list],
                         ["generation/1", "generation/2"])
        self.assertLessEqual(attempts[0]["end_s"], attempts[1]["start_s"])

    async def test_wrong_value_stops_the_recovery_measurement(self):
        with patch("swim_recovery.readback_once", side_effect=RuntimeError("wrong receipt")) as probe:
            with self.assertRaisesRegex(RuntimeError, "wrong receipt"):
                await first_readback({}, "hub", "worker", time.monotonic(), "generation")
        probe.assert_awaited_once()


class MembershipAgreementTests(unittest.IsolatedAsyncioTestCase):
    @staticmethod
    def digest(node, version):
        return b"\x10\x00" + put_str(node) + put_varint(version) + b"\x00"

    async def test_mixed_latest_digests_wait_for_agreement(self):
        views = MembershipObservations()
        with patch("swim_recovery.time") as clock:
            clock.monotonic.return_value = 100
            since = views.begin()
            views.record("a", self.digest("a", 7))
            async def advance(_):
                clock.monotonic.return_value += 1
                if clock.monotonic.return_value == 101:
                    views.record("a", self.digest("a", 8))
                    views.record("b", self.digest("b", 7))
                else:
                    views.record("b", self.digest("b", 8))
                    views.record("a", self.digest("a", 8))
            with patch("swim_recovery.asyncio.sleep", side_effect=advance):
                result = await views.wait(["a", "b"], {7, 8}, since, [], timeout=3)
        self.assertEqual(result, {"a": (8, 1), "b": (8, 2)})

    async def test_new_phase_and_intervening_gossip_require_fresh_evidence(self):
        views = MembershipObservations()
        digest = self.digest("a", 7)
        for message in (None, self.digest("other", 7), b"\x10\x01", digest[:-1] + b"\x01\x00"):
            with self.subTest(message=message), patch("swim_recovery.time") as clock:
                clock.monotonic.return_value = 10
                since = views.begin()
                views.record("a", digest)
                if message is None:
                    since = views.begin()
                else:
                    views.record("a", message)
                clock.monotonic.return_value = 12
                with self.assertRaisesRegex(RuntimeError, "agreement timed out"):
                    await views.wait(["a"], {7}, since, [], timeout=1)

    async def test_an_agreement_first_observed_after_deadline_fails(self):
        views = MembershipObservations()
        with patch("swim_recovery.time") as clock:
            clock.monotonic.return_value = 10
            since = views.begin()
            clock.monotonic.return_value = 13
            views.record("a", self.digest("a", 7))
            with self.assertRaisesRegex(RuntimeError, "agreement timed out"):
                await views.wait(["a"], {7}, since, [], timeout=2)


class BridgeCapacityTests(unittest.TestCase):
    def test_host_connections_to_all_300_containers_count_towards_capacity(self):
        with tempfile.TemporaryDirectory() as temp:
            limit = Path(temp) / "gc_thresh3"
            with patch("compose_mesh.Path", return_value=limit):
                for capacity in (1024, 1217):
                    with self.subTest(capacity=capacity):
                        limit.write_text(str(capacity))
                        with self.assertRaisesRegex(RuntimeError, "1218 planned entries"):
                            check_bridge_capacity(6, 50)
                limit.write_text("1218")
                check_bridge_capacity(6, 50)


class BridgeAddressTests(unittest.TestCase):
    def test_probes_use_recorded_containers_on_the_worker_bridge(self):
        services = {"hub": {"networks": ["hubs", "segment-0"]}, "worker": {}}
        identities = {"hub": "a" * 64, "worker": "b" * 64}
        listing = [f"{identities['hub']} hub lab_hubs,lab_segment-0",
                   f"{identities['worker']} worker lab_default"]
        networks = {"lab_segment-0": {identities["hub"]: {"IPv4Address": "172.21.0.2/16"}},
                    "lab_default": {identities["worker"]: {"IPv4Address": "172.22.0.3/16"}}}

        for fault in ("none", "replaced", "extra network", "missing service", "duplicate service",
                      "bridge replaced endpoint", "empty IP"):
            with self.subTest(fault=fault):
                rows = listing.copy()
                endpoint = dict(networks["lab_default"])
                if fault == "replaced":
                    rows[1] = rows[1].replace(identities["worker"], "c" * 64)
                if fault == "extra network":
                    rows[0] += ",other"
                if fault == "missing service":
                    rows.pop()
                if fault == "duplicate service":
                    rows.append(rows[1])
                if fault == "bridge replaced endpoint":
                    endpoint["c" * 64] = endpoint.pop(identities["worker"])
                if fault == "empty IP":
                    endpoint[identities["worker"]] = {"IPv4Address": ""}
                bridges = [f"lab_default {json.dumps(endpoint)}",
                           f"lab_segment-0 {json.dumps(networks['lab_segment-0'])}"]
                with patch("compose_mesh.subprocess.check_output",
                           side_effect=["\n".join(rows), "\n".join(bridges)]) as docker:
                    if fault == "none":
                        actual = service_addresses(services, "lab", identities)
                        self.assertEqual(actual, {"hub": "172.21.0.2", "worker": "172.22.0.3"})
                        self.assertEqual(docker.call_args.args[0][-2:], ["lab_default", "lab_segment-0"])
                    else:
                        with self.assertRaises(RuntimeError):
                            service_addresses(services, "lab", identities)


class SessionGraphTests(unittest.TestCase):
    def test_health_capture_requires_current_complete_records_from_each_running_container(self):
        cids = {"fold-c0-n0": "a" * 64, "fold-c1-n0": "b" * 64}
        config = {"healthcheck": {"test": ["CMD", "/test-health"]}}
        addresses = ["0100000A:1234", "0200000A:2345"]
        with tempfile.TemporaryDirectory() as temp:
            capture = HealthcheckCapture(Path(temp), dict.fromkeys(cids, config))
            for fault in ("none", "stale", "partial", "replaced", "missing edge", "extra edge",
                          "duplicate node", "duplicate service", "absent service"):
                with self.subTest(fault=fault), patch("sessions.time") as clock:
                    clock.monotonic.return_value = 0

                    def publish(*args, **kwargs):
                        token = (capture.control / "request").read_text().strip()
                        listing = []
                        for i, (name, cid) in enumerate(cids.items()):
                            listing.append(f"{cid} {name}")
                            node = "fold-c0-n0" if fault == "duplicate node" else name
                            local, peer = addresses[i], addresses[1-i]
                            rows = [f"node {node}", f"fd {node} 11", f"tcp 11 {local} {peer}"]
                            if fault == "missing edge" and i == 1:
                                rows.pop()
                            if fault == "extra edge":
                                rows.extend([f"fd {node} 12", f"tcp 12 {local[:-1]}0 {peer[:-1]}0"])
                            end = f"end {token} {cid[:12]}"
                            if i == 1 and fault == "stale":
                                end = f"end old-round {cid[:12]}"
                            if i == 1 and fault == "replaced":
                                end = f"end {token} {'c' * 12}"
                            if i == 0 or fault != "partial":
                                rows.append(end)
                            capture.files[name].write_text("\n".join(rows) + "\n")
                        if fault == "duplicate service":
                            listing.append(listing[0])
                        if fault == "absent service":
                            listing.pop()
                        return "\n".join(listing)

                    def expire(_seconds):
                        clock.monotonic.return_value = 61

                    clock.sleep.side_effect = expire
                    with patch("sessions.subprocess.check_output", side_effect=publish), redirect_stdout(StringIO()):
                        def check():
                            verify("project", "compose.yaml", "fold", 2, 1, deadline=60, capture=capture)

                        if fault == "none":
                            check()
                            self.assertEqual(capture.container_ids, cids)
                        elif fault in ("stale", "partial", "replaced"):
                            with self.assertRaises(TimeoutError):
                                check()
                        else:
                            with self.assertRaises(RuntimeError):
                                check()
                    self.assertFalse((capture.control / "request").exists())

    def check_pair(self, left, right, *, shared_namespace=False, clock=None):
        def proc(address, port):
            packed = ip_address(address).packed
            words = "".join(f"{word:08X}" for word, in struct.iter_unpack("=I", packed))
            return f"{words}:{port:04X}"

        def row(node, inode, local, peer):
            return f"node {node}\nfd {node} {inode}\ntcp {inode} {local} {peer}\n"

        a = row("fold-c0-n0", 11, proc(left[0], 32100), proc(left[1], 9801))
        b = row("fold-c1-n0", 13, proc(right[0], 9801), proc(right[1], 32100))
        captures = {"one": a + b} if shared_namespace else {"one": a, "two": b}

        def output(command, *, text, timeout):
            if command[:2] == ["docker", "compose"]:
                if clock:
                    self.assertEqual(timeout, 60)
                    clock.monotonic.return_value = 100
                return "\n".join(captures)
            if clock:
                self.assertEqual(timeout, 20)
                clock.monotonic.return_value = 121
            return captures[command[2]]

        with patch("sessions.subprocess.check_output", side_effect=output), redirect_stdout(StringIO()):
            verify("project", "compose.yaml", "fold", 2, 1, deadline=120 if clock else None)

    def test_late_matching_container_graph_exhausts_the_shared_budget(self):
        with patch("sessions.time") as clock:
            clock.monotonic.return_value = 60
            pair = ("127.0.0.1", "127.0.0.1")
            with self.assertRaisesRegex(TimeoutError, "session inventory"):
                self.check_pair(pair, pair, shared_namespace=True, clock=clock)

    def test_loopback_requires_the_same_network_namespace(self):
        for addr in ("127.0.0.1", "::1", "::ffff:127.0.0.1"):
            with self.subTest(addr=addr):
                pair = (addr, addr)
                self.check_pair(pair, pair, shared_namespace=True)
                with self.assertRaisesRegex(RuntimeError, "missing sessions"):
                    self.check_pair(pair, pair)

    def test_ipv4_client_pairs_with_dual_stack_server_on_another_bridge_endpoint(self):
        self.check_pair(("10.23.0.2", "10.23.0.3"), ("::ffff:10.23.0.3", "::ffff:10.23.0.2"))

    @unittest.skipUnless(Path("/proc/net/tcp6").is_file() and socket.has_dualstack_ipv6(),
                         "requires the Linux dual-stack TCP tables")
    def test_process_inventory_finds_both_ends_of_a_live_dual_stack_socket(self):
        processes = {"fixture": SimpleNamespace(pid=os.getpid())}
        baseline = connected_pairs(processes)
        with socket.socket(socket.AF_INET6, socket.SOCK_STREAM) as server:
            server.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
            server.bind(("::ffff:127.0.0.1", 0))
            server.listen(1)
            port = server.getsockname()[1]
            with socket.create_connection(("127.0.0.1", port), timeout=3):
                accepted, _ = server.accept()
                with accepted:
                    self.assertEqual(connected_pairs(processes), baseline + Counter({("fixture", "fixture"): 1}))


if __name__ == "__main__":
    unittest.main()
