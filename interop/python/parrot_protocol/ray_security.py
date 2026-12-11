# SPDX-License-Identifier: AGPL-3.0-only
"""TLS and direct-peer authorization policy for the Ray gateway."""

import json
import os
import selectors
import signal
import socket
import ssl
import sys
import threading
import time
import unicodedata
from contextlib import contextmanager
from dataclasses import dataclass, field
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
    versions: dict
    paths: tuple
    outbound: bool
    require_crl: bool
    _lock: object = field(default_factory=threading.Lock, init=False)
    _reload_lock: object = field(default_factory=threading.Lock, init=False)
    _sockets: set = field(default_factory=set, init=False)
    _retired: object = field(default_factory=threading.Event, init=False)

    @classmethod
    def from_environment(cls, *, outbound=False):
        mode = os.environ.get('PARROT_SECURITY_MODE', 'insecure-development')
        paths = ('PARROT_TLS_CA', 'PARROT_TLS_CERT', 'PARROT_TLS_KEY')
        if mode == 'insecure-development':
            if any(k in os.environ for k in (*paths, 'PARROT_TLS_PEER', 'PARROT_RAY_ACTOR_ACL',
                                             'PARROT_ADMIN_NODES', 'PARROT_TLS_REQUIRE_CRL')):
                raise ValueError('gateway security options require mtls')
            return None
        if mode != 'mtls':
            raise ValueError('unknown gateway security mode')
        if not all(os.environ.get(k) for k in paths):
            raise ValueError('mtls requires CA, certificate and key files')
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
        required = os.environ.get('PARROT_TLS_REQUIRE_CRL', 'false')
        if required not in ('true', 'false'):
            raise ValueError('PARROT_TLS_REQUIRE_CRL expects true or false')
        from . import ray_credentials
        paths = tuple(os.environ[p] for p in paths)
        require_crl = required == 'true'
        server, client, versions = ray_credentials.load(paths, node, outbound, require_crl)
        return cls(node, upstream, rules, admins, server, client, versions, paths, outbound, require_crl)

    def reload(self):
        from . import ray_credentials
        with self._reload_lock:
            server, client, versions = ray_credentials.load(self.paths, self.node, self.outbound, self.require_crl)
            with self._lock:
                ray_credentials.check_successor(self.versions, versions)
                self.server, self.client, self.versions = server, client, versions
                self._retired.set()
                self._retired = threading.Event()
                for raw in self._sockets:
                    try:
                        raw.shutdown(socket.SHUT_RDWR)
                    except OSError:
                        pass
                self._sockets = set()

    def allows_actor(self, peer, frame, logical):
        if frame.path.startswith('parrot://') and not frame.path.startswith('parrot://' + self.node + '/'):
            return False
        return self.actors is None or (frame.hop_count == 0 and peer in self.actors.get(logical, ()))

    @contextmanager
    def connect(self, raw, expected, timeout, parent=None):
        with self._lock:
            generation = self._retired
            if parent is not None and parent is not generation:
                raise ValueError('direct link parent credentials retired')
            context = self.server if expected is None else self.client
            sockets = self._sockets
            sockets.add(raw)
        try:
            with self._handshake(context, raw, expected, timeout, generation) as authenticated:
                yield authenticated
        finally:
            with self._lock:
                sockets.discard(raw)

    @contextmanager
    def _handshake(self, context, raw, expected, timeout, generation):
        # Keep raw owned by the connection driver so shutdown also interrupts
        # a TLS handshake or a writer waiting on the duplicate descriptor.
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
                if generation.is_set():
                    raise ValueError('TLS credentials retired during handshake')
                yield _TLSStream(raw, tls, generation), name, grants


@contextmanager
def reload_on_hup(security, wire_keys=None):
    if ((security is None and wire_keys is None) or not hasattr(signal, 'SIGHUP')
            or threading.current_thread() is not threading.main_thread()):
        yield
        return
    # The Python signal handler can interrupt a driver while it holds a lock.
    # Send a wakeup only; perform validation and retirement on an owned thread.
    read, write = socket.socketpair()
    with read, write:
        write.setblocking(False)

        def wake(_signal, _frame):
            try:
                write.send(b'H')
            except BlockingIOError:
                pass

        def run():
            while read.recv(4096):
                if security is not None:
                    try:
                        security.reload()
                    except Exception as error:
                        print(f'[ray-gw] mTLS reload rejected: {error}', file=sys.stderr, flush=True)
                    else:
                        print('[ray-gw] mTLS credentials reloaded', file=sys.stderr, flush=True)
                if wire_keys is not None:
                    try:
                        changed = wire_keys.reload()
                    except Exception as error:
                        print(f'[ray-gw] Wire key reload rejected: {error}', file=sys.stderr, flush=True)
                    else:
                        status = 'reloaded' if changed else 'unchanged'
                        print(f'[ray-gw] Wire key {status}', file=sys.stderr, flush=True)

        thread = threading.Thread(target=run, name='parrot-ray-tls-reload')
        thread.start()
        try:
            previous = signal.signal(signal.SIGHUP, wake)
            try:
                yield
            finally:
                signal.signal(signal.SIGHUP, previous)
        finally:
            write.shutdown(socket.SHUT_WR)
            thread.join()


class _TLSStream:
    """Share one OpenSSL object between the Wire reader and outbox writer.

    Serialize OpenSSL calls, but release the lock before waiting on the network
    so a quiet reader cannot block an outgoing reply.
    """

    def __init__(self, raw, tls, generation):
        self.raw = raw
        self.tls = tls
        self.generation = generation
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
