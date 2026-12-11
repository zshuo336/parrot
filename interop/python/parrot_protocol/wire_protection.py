# SPDX-License-Identifier: AGPL-3.0-only
"""Paired endpoint protection for a direct Parrot Wire stream."""
from contextlib import contextmanager
from dataclasses import replace
import hashlib
import hmac
import os
import socket
import stat
import struct
import threading

from . import wire

_DOMAIN = b'Parrot Wire direct AEAD v1\0'
_EXT = bytes([21, 65, 0, 1])
_TAG_BYTES = 16


class WireProtection:
    """Operator-provisioned 32-byte pairwise key and the expected peer name."""

    def __init__(self, peer_node, key_file):
        if not isinstance(peer_node, str) or not peer_node or '\0' in peer_node:
            raise ValueError('invalid protected Wire peer name')
        self._key_file = os.path.abspath(key_file)
        def open_key(path, flags):
            return os.open(path, flags | getattr(os, 'O_NONBLOCK', 0) | getattr(os, 'O_NOCTTY', 0))
        with open(self._key_file, 'rb', opener=open_key) as source:
            if not stat.S_ISREG(os.fstat(source.fileno()).st_mode):
                raise ValueError('protected Wire key requires a regular file')
            self._key = source.read(33)
        if len(self._key) != 32:
            raise ValueError('protected Wire key must contain exactly 32 binary bytes')
        from cryptography.hazmat.primitives.ciphers.aead import AESGCM
        self._aead = AESGCM
        self.peer_node = peer_node

    @classmethod
    def from_environment(cls):
        peer = os.environ.get('PARROT_WIRE_PEER')
        path = os.environ.get('PARROT_WIRE_KEY_FILE')
        if peer is None and path is None:
            return None
        if not peer or not path:
            raise ValueError('PARROT_WIRE_PEER and PARROT_WIRE_KEY_FILE must be configured together')
        return cls(peer, path)

    def _mac(self, hello, prefix):
        role = b'ack' if hello else b'hello'
        return hmac.digest(self._key, _DOMAIN + role + hashlib.sha256(hello).digest() + prefix, 'sha256')

    def sign(self, body, hello=b''):
        prefix = body + _EXT + os.urandom(32)
        return prefix + self._mac(hello, prefix)

    def verify(self, body, peer_node, hello=b''):
        if (peer_node != self.peer_node or len(body) < 68 or body[-68:-64] != _EXT
                or not hmac.compare_digest(self._mac(hello, body[:-32]), body[-32:])):
            raise ValueError('protected Wire peer or handshake authentication failed')

    def channel(self, hello, ack, *, dialer):
        from cryptography.hazmat.primitives import hashes
        from cryptography.hazmat.primitives.kdf.hkdf import HKDF
        transcript = hashlib.sha256(hashlib.sha256(hello).digest() + hashlib.sha256(ack).digest()).digest()
        material = HKDF(algorithm=hashes.SHA256(), length=64, salt=transcript,
                        info=_DOMAIN + b'traffic').derive(self._key)
        outbound, inbound = material[:32], material[32:]
        if not dialer:
            outbound, inbound = inbound, outbound
        return _Channel(self._aead(outbound), self._aead(inbound))


class GatewayWireKeys:
    """Track sockets by key generation, including sockets still in the handshake."""

    def __init__(self, protection):
        self._current = protection
        self._lock = threading.Lock()
        self._reload_lock = threading.Lock()
        self._sockets = set()
        self._retired = threading.Event()

    @contextmanager
    def connection(self, raw):
        with self._lock:
            sockets = self._sockets
            sockets.add(raw)
            session = self._current, self._retired
        try:
            yield session
        finally:
            with self._lock:
                sockets.discard(raw)

    def reload(self):
        with self._reload_lock:
            current = self._current
            successor = WireProtection(current.peer_node, current._key_file)
            if hmac.compare_digest(current._key, successor._key):
                return False
            with self._lock:
                self._retired.set()
                self._current = successor
                self._retired = threading.Event()
                for raw in self._sockets:
                    try:
                        raw.shutdown(socket.SHUT_RDWR)
                    except OSError:
                        pass
                self._sockets = set()
            return True


class _Channel:
    def __init__(self, outbound, inbound):
        self._out = outbound
        self._in = inbound
        self._sent = self._received = 0
        self._sent_bytes = self._received_bytes = 0

    @staticmethod
    def _nonce(count, total_bytes):
        if count >= 1 << 24 or total_bytes > 1 << 34:
            raise ValueError('protected Wire session limit reached; reconnect')
        return count.to_bytes(12, 'big')

    def seal(self, frame, limit):
        if frame.flags & wire.FLAG_APP_ENCRYPTED:
            raise ValueError('Wire frame is already protected')
        header = replace(frame, flags=frame.flags | wire.FLAG_APP_ENCRYPTED, payload=b'').encode()
        size = len(header) - 4 + len(frame.payload) + _TAG_BYTES
        if size > min(limit, wire.MAX_FRAME_LEN):
            raise ValueError('protected Wire frame exceeds negotiated limit')
        charged = self._sent_bytes + size
        nonce = self._nonce(self._sent, charged)
        ciphertext = self._out.encrypt(nonce, frame.payload, header[4:])
        self._sent += 1
        self._sent_bytes = charged
        return struct.pack('<I', size) + header[4:] + ciphertext

    def open(self, frame):
        from cryptography.exceptions import InvalidTag
        if not frame.flags & wire.FLAG_APP_ENCRYPTED:
            raise ValueError('expected a protected Wire frame')
        header = replace(frame, payload=b'').encode()[4:]
        charged = self._received_bytes + len(header) + len(frame.payload)
        nonce = self._nonce(self._received, charged)
        try:
            plaintext = self._in.decrypt(nonce, frame.payload, header)
        except InvalidTag:
            raise ValueError('protected Wire frame authentication failed') from None
        self._received += 1
        self._received_bytes = charged
        return replace(frame, flags=frame.flags & ~wire.FLAG_APP_ENCRYPTED, payload=plaintext)
