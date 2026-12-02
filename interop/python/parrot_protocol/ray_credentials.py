# SPDX-License-Identifier: AGPL-3.0-only
"""Validate one immutable PEM snapshot before publishing either TLS context."""
import re
import ssl
import tempfile
from datetime import datetime, timezone
from pathlib import Path

from cryptography import x509
from cryptography.hazmat.primitives import hashes
from cryptography.x509.oid import ExtendedKeyUsageOID, NameOID
from OpenSSL import crypto


_PEM = re.compile(rb'-----BEGIN (CERTIFICATE|X509 CRL)-----\s+[A-Za-z0-9+/=\s]+?-----END \1-----')


def _read(path):
    with open(path, 'rb') as f:
        data = f.read(1024 * 1024 + 1)
    if not 0 < len(data) <= 1024 * 1024:
        raise ValueError('invalid TLS file size')
    return data


def _items(data):
    offset = 0
    items = []
    for match in _PEM.finditer(data):
        if data[offset:match.start()].strip() or len(items) >= 128:
            raise ValueError('invalid TLS PEM bundle')
        items.append((match[1], match[0]))
        offset = match.end()
    if not items or data[offset:].strip():
        raise ValueError('invalid TLS PEM bundle')
    return items


def _extension(obj, cls):
    try:
        return obj.extensions.get_extension_for_class(cls).value
    except x509.ExtensionNotFound:
        return None


def _can_sign(issuer, crl):
    usage = _extension(issuer, x509.KeyUsage)
    basic = _extension(issuer, x509.BasicConstraints)
    return (issuer.subject == crl.issuer and basic is not None and basic.ca and
            (usage is None or usage.crl_sign) and crl.is_signature_valid(issuer.public_key()))


def load(paths, node, outbound, require_crl):
    ca, certificate, key = (_read(p) for p in paths)
    chain_items = _items(certificate)
    if any(kind != b'CERTIFICATE' for kind, _ in chain_items):
        raise ValueError('unexpected item in local certificate chain')
    chain = [x509.load_pem_x509_certificate(pem) for _, pem in chain_items]
    names = chain[0].subject.get_attributes_for_oid(NameOID.COMMON_NAME)
    if len(names) != 1 or names[0].value != node:
        raise ValueError('local TLS certificate node identity mismatch')
    usage = _extension(chain[0], x509.ExtendedKeyUsage)
    purpose = ExtendedKeyUsageOID.CLIENT_AUTH if outbound else ExtendedKeyUsageOID.SERVER_AUTH
    if usage is not None and purpose not in usage and ExtendedKeyUsageOID.ANY_EXTENDED_KEY_USAGE not in usage:
        raise ValueError('local TLS certificate lacks required purpose')

    store = crypto.X509Store()
    roots, lists = [], []
    for kind, pem in _items(ca):
        if kind == b'CERTIFICATE':
            cert = x509.load_pem_x509_certificate(pem)
            roots.append(cert)
            store.add_cert(crypto.X509.from_cryptography(cert))
        else:
            lists.append(x509.load_pem_x509_crl(pem))
    if not roots or (require_crl and not lists):
        raise ValueError('required CA or CRL missing from trust bundle')
    now = datetime.now(timezone.utc)
    versions = {}
    for crl in lists:
        issuer = crl.issuer.public_bytes()
        if (issuer in versions or crl.next_update_utc is None or
                not crl.last_update_utc <= now < crl.next_update_utc or
                _extension(crl, x509.IssuingDistributionPoint) is not None or
                _extension(crl, x509.DeltaCRLIndicator) is not None or
                any(ext.critical for ext in crl.extensions)):
            raise ValueError('expected one current full CRL per issuer')
        if not any(_can_sign(cert, crl) for cert in roots + chain[1:]):
            raise ValueError('unverified CRL signature')
        serial = _extension(crl, x509.CRLNumber)
        versions[issuer] = (crl.last_update_utc, serial.crl_number if serial else None, crl.fingerprint(hashes.SHA256()))
        store.add_crl(crl)
    if lists:
        store.set_flags(crypto.X509StoreFlags.CRL_CHECK | crypto.X509StoreFlags.CRL_CHECK_ALL)
    try:
        crypto.X509StoreContext(store, crypto.X509.from_cryptography(chain[0]),
                                [crypto.X509.from_cryptography(c) for c in chain[1:]]).verify_certificate()
    except crypto.X509StoreContextError as e:
        raise ValueError('local TLS chain verification failed') from e

    server = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    client = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    client.hostname_checks_common_name = False
    # CPython requires file paths to load a key and to import CA bundles with
    # CRLs. Both contexts must consume the exact bytes that passed preflight.
    with tempfile.TemporaryDirectory() as directory:
        files = [Path(directory) / name for name in ('ca.pem', 'cert.pem', 'key.pem')]
        for path, data in zip(files, (ca, certificate, key)):
            with path.open('xb') as f:
                f.write(data)
        for ctx in (server, client):
            ctx.minimum_version = ssl.TLSVersion.TLSv1_2
            ctx.verify_mode = ssl.CERT_REQUIRED
            ctx.load_verify_locations(cafile=str(files[0]))
            if lists:
                if ctx.cert_store_stats()['crl'] != len(lists):
                    raise ValueError('TLS context did not import every CRL')
                ctx.verify_flags |= ssl.VERIFY_CRL_CHECK_CHAIN
            ctx.load_cert_chain(str(files[1]), str(files[2]), password=lambda: b'')
    return server, client, versions


def check_successor(old, new):
    for issuer, (issued, number, digest) in old.items():
        if issuer in new:
            later, next_number, next_digest = new[issuer]
            if next_digest == digest:
                continue
            advanced = (later > issued if number is None else
                        next_number is not None and next_number > number)
            if later >= issued and advanced:
                continue
        raise ValueError('credential reload removed or rolled back an issuer CRL')
