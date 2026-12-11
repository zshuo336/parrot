# SPDX-License-Identifier: AGPL-3.0-only
"""Relay one handshake and one business exchange without an endpoint key."""
import json
import socket
import struct
import sys


def relay(reader, destination):
    prefix = reader.read(4)
    size, = struct.unpack('<I', prefix)
    assert 28 <= size <= 1 << 20
    body = reader.read(size)
    assert len(body) == size
    destination.sendall(prefix + body)
    return (prefix + body).hex()


with socket.socket() as listener:
    listener.bind(('127.0.0.1', 0))
    listener.listen(1)
    listener.settimeout(15)
    print(listener.getsockname()[1], flush=True)
    with listener.accept()[0] as source, socket.create_connection(('127.0.0.1', int(sys.argv[1])), 15) as target:
        source.settimeout(15)
        with source.makefile('rb') as source_in, target.makefile('rb') as target_in:
            records = [relay(source_in, target), relay(target_in, source),
                       relay(source_in, target), relay(target_in, source)]
            print(json.dumps(records), flush=True)
