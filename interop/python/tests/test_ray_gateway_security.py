# SPDX-License-Identifier: AGPL-3.0-only
import socket
import ssl
import subprocess
import threading

import pytest

from parrot_protocol.ray_gw import ParrotDispatcher, RayAdminState, _ConnectionDrivers
from parrot_protocol.ray_security import GatewaySecurity


@pytest.fixture
def certificates(tmp_path_factory):
    directory = tmp_path_factory.mktemp('ray-gateway-test-cert')
    cert, key = directory / 'cert.pem', directory / 'key.pem'
    subprocess.run(['openssl', 'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
                    '-subj', '/CN=ray.test', '-keyout', str(key), '-out', str(cert)],
                   check=True, capture_output=True)
    return cert, key


@pytest.fixture
def configured(monkeypatch, certificates):
    cert, key = certificates
    for name, value in [('PARROT_SECURITY_MODE', 'mtls'), ('PARROT_TLS_CA', str(cert)),
                        ('PARROT_TLS_CERT', str(cert)), ('PARROT_TLS_KEY', str(key)),
                        ('PARROT_NODE_ID', 'ray.test')]:
        monkeypatch.setenv(name, value)


@pytest.mark.parametrize('name,value', [
    ('PARROT_SECURITY_MODE', 'insecure-development'), ('PARROT_TLS_KEY', ''),
    ('PARROT_RAY_ACTOR_ACL', '{"/user/state": [], "/user/state": ["reader"]}'),
    ('PARROT_RAY_ACTOR_ACL', '{"/user/state": "reader"}'),
    ('PARROT_RAY_ACTOR_ACL', '{"/user/..": []}'), ('PARROT_ADMIN_NODES', 'admin,,reader'),
    ('PARROT_TLS_PEER', 'hub/other'),
])
def test_invalid_policy_fails_before_gateway_start(configured, monkeypatch, name, value):
    monkeypatch.setenv(name, value)
    with pytest.raises(ValueError):
        GatewaySecurity.from_environment()


def test_shutdown_interrupts_incomplete_tls_handshake(configured, monkeypatch):
    security = GatewaySecurity.from_environment()
    entered = threading.Event()
    original = ssl.SSLSocket.do_handshake

    def handshake(self, *args, **kwargs):
        entered.set()
        return original(self, *args, **kwargs)

    monkeypatch.setattr(ssl.SSLSocket, 'do_handshake', handshake)
    local, peer = socket.socketpair()
    with local, peer:
        owner = _ConnectionDrivers()
        owner.start(local, ParrotDispatcher(), None, None, RayAdminState(security))
        stopped = threading.Thread(target=owner.close)
        try:
            assert entered.wait(2)
            stopped.start()
            stopped.join(2)
            assert not stopped.is_alive(), 'shutdown waited for the TLS handshake deadline'
            assert local.fileno() == -1
            peer.settimeout(2)
            assert peer.recv(1) == b''
        finally:
            peer.close()
            owner.close()
            if stopped.ident is not None:
                stopped.join(2)
