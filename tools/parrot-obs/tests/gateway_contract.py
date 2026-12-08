# SPDX-License-Identifier: AGPL-3.0-only
"""Checks shared by the live gateway acceptance clients."""


def require(condition, detail):
    if not condition:
        raise AssertionError(detail)


def expect(label, actual, expected):
    if actual != expected:
        raise AssertionError(f'{label}: expected {expected!r}, got {actual!r}')


def receive_frame(sock, decoder):
    while True:
        frame = decoder.next_frame()
        if frame is not None:
            return frame
        chunk = sock.recv(65536)
        if not chunk:
            raise EOFError('gateway closed before reply')
        decoder.feed(chunk)
