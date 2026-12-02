# SPDX-License-Identifier: AGPL-3.0-only
"""TLS and direct-peer authorization policy for the Ray gateway."""

import json
import os
import selectors
import socket
import ssl
import threading
import time
import unicodedata
from contextlib import contextmanager
from dataclasses import dataclass
from typing import Optional


def principal(name):
    if (not isinstance(name, str) or not name or len(name.encode()) > 65535 or
            any(c.isspace() or unicodedata.category(c) == 'Cc' or c in '/@?#' for c in name)):
        raise ValueError('invalid TLS node identity')
    return name


def _unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError('duplicate Ray actor ACL path')
        result[key] = value
    return result


@dataclass
class GatewaySecurity:
    node: str
    upstream: Optional[str]
    actors: Optional[dict]
    admins: frozenset
    server: ssl.SSLContext
    client: ssl.SSLContext

    @classmethod
    def from_environment(cls):
        mode = os.environ.get('PARROT_SECURITY_MODE', 'insecure-development')
        paths = ('PARROT_TLS_CA', 'PARROT_TLS_CERT', 'PARROT_TLS_KEY')
        if mode == 'insecure-development':
            if any(k in os.environ for k in (*paths, 'PARROT_TLS_PEER', 'PARROT_RAY_ACTOR_ACL',
                                             'PARROT_ADMIN_NODES')):
                raise ValueError('gateway security options require mtls')
            return None
        if mode != 'mtls':
            raise ValueError('unknown gateway security mode')
        if not all(os.environ.get(k) for k in paths):
            raise ValueError('mtls requires CA, certificate and key files')
        server = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        client = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        client.hostname_checks_common_name = False
        for ctx in (server, client):
            ctx.minimum_version = ssl.TLSVersion.TLSv1_2
            ctx.verify_mode = ssl.CERT_REQUIRED
            ctx.load_verify_locations(cafile=os.environ[paths[0]])
            ctx.load_cert_chain(os.environ[paths[1]], os.environ[paths[2]],
                                password=lambda: b'')
        rules = None
        if 'PARROT_RAY_ACTOR_ACL' in os.environ:
            rules = json.loads(os.environ['PARROT_RAY_ACTOR_ACL'], object_pairs_hook=_unique_object)
            if not isinstance(rules, dict):
                raise ValueError('Ray actor ACL must map local paths to node lists')
            for path, nodes in rules.items():
                if (not path.startswith('/user/') or not path[6:] or path[6:] in ('.', '..') or
                        len(path[6:]) > 260 or not all(c.isalnum() or c in '-_.' for c in path[6:]) or
                        not isinstance(nodes, list)):
                    raise ValueError('invalid Ray actor ACL entry')
                rules[path] = frozenset(principal(n) for n in nodes)
        names = os.environ.get('PARROT_ADMIN_NODES', '').strip()
        admins = frozenset(principal(n.strip()) for n in names.split(',')) if names else frozenset()
        node = principal(os.environ.get('PARROT_NODE_ID', 'ray-gw-1'))
        upstream = principal(os.environ['PARROT_TLS_PEER']) if 'PARROT_TLS_PEER' in os.environ else None
        return cls(node, upstream, rules, admins, server, client)

    def allows_actor(self, peer, frame, logical):
        if frame.path.startswith('parrot://') and not frame.path.startswith('parrot://' + self.node + '/'):
            return False
        return self.actors is None or (frame.hop_count == 0 and peer in self.actors.get(logical, ()))

    @contextmanager
    def connect(self, raw, expected, timeout):
        # Keep raw owned by the connection driver so shutdown also interrupts
        # a TLS handshake or a writer waiting on the duplicate descriptor.
        context = self.server if expected is None else self.client
        with raw.dup() as duplicate:
            with context.wrap_socket(duplicate, server_side=expected is None, server_hostname=expected,
                                     do_handshake_on_connect=False) as tls:
                tls.settimeout(timeout)
                tls.do_handshake()
                subject = tls.getpeercert()['subject']
                names = [v for rdn in subject for k, v in rdn if k == 'commonName']
                if len(names) != 1 or (expected is not None and names[0] != expected):
                    raise ValueError('TLS certificate node identity mismatch')
                name = principal(names[0])
                grants = {v for rdn in subject for k, v in rdn if k == 'organizationalUnitName'}
                tls.setblocking(False)
                yield _TLSStream(raw, tls), name, grants


class _TLSStream:
    """Share one OpenSSL object between the Wire reader and outbox writer.

    Serialize OpenSSL calls, but release the lock before waiting on the network
    so a quiet reader cannot block an outgoing reply.
    """

    def __init__(self, raw, tls):
        self.raw = raw
        self.tls = tls
        self.lock = threading.Lock()
        self.timeout = None

    def settimeout(self, value):
        self.timeout = value

    def _io(self, operation, value, deadline):
        while True:
            try:
                with self.lock:
                    return operation(value)
            except ssl.SSLWantReadError:
                event = selectors.EVENT_READ
            except ssl.SSLWantWriteError:
                event = selectors.EVENT_WRITE
            remaining = None if deadline is None else deadline - time.monotonic()
            with selectors.DefaultSelector() as selector:
                selector.register(self.tls, event)
                if (remaining is not None and remaining <= 0) or not selector.select(remaining):
                    raise socket.timeout('TLS I/O deadline elapsed')

    def _deadline(self):
        return None if self.timeout is None else time.monotonic() + self.timeout

    def recv(self, size):
        return self._io(self.tls.recv, size, self._deadline())

    def sendall(self, data):
        remaining = memoryview(data)
        deadline = self._deadline()
        while remaining:
            sent = self._io(self.tls.send, remaining, deadline)
            if not sent:
                raise OSError('TLS connection closed during write')
            remaining = remaining[sent:]

    def shutdown(self, how):
        self.raw.shutdown(how)
