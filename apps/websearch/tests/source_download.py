# SPDX-License-Identifier: AGPL-3.0-only
"""Check the public source offer over HTTP against the checkout that built the executable."""
import hashlib
from html.parser import HTMLParser
import io
import os
import re
import subprocess
import tarfile
from urllib.error import HTTPError
from urllib.request import ProxyHandler, build_opener


class SourceLinks(HTMLParser):
    def __init__(self):
        super().__init__()
        self.links = []

    def handle_starttag(self, tag, attributes):
        attrs = dict(attributes)
        if tag == "a" and "download" in attrs:
            self.links.append(attrs.get("href", ""))


def verify_members(data, checkout):
    expected = {}
    for line in (checkout / "apps/websearch/source-files.txt").read_text().splitlines():
        mode, name = line.split(" ", 1)
        expected["parrot-websearch/" + name] = (checkout / name, int(mode, 8))
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
        for member in archive:
            if member.name not in expected or not member.isfile():
                raise ValueError(f"unexpected source member {member.name}")
            source, mode = expected.pop(member.name)
            if member.mode != mode or archive.extractfile(member).read() != source.read_bytes():
                raise ValueError(f"source differs from checkout: {member.name}")
    if expected:
        raise ValueError(f"missing source member {next(iter(expected))}")


def download(port, checkout):
    base = f"http://127.0.0.1:{port}"
    http = build_opener(ProxyHandler({}))
    routes = set()
    for page in ("/", "/docs", "/terms", "/search?q=parrot"):
        with http.open(base + page, timeout=10) as response:
            parser = SourceLinks()
            parser.feed(response.read().decode())
        if len(parser.links) != 1 or not re.fullmatch(r"/source/[a-f0-9]{64}\.tar\.gz", parser.links[0]):
            raise ValueError(f"missing versioned source download on {page}")
        routes.update(parser.links)
    if len(routes) != 1:
        raise ValueError("pages offered different versions")
    route = routes.pop()
    with http.open(base + route, timeout=30) as response:
        data = response.read()
        if (response.status != 200 or response.headers.get_content_type() != "application/gzip"
                or len(data) != int(response.headers["Content-Length"])):
            raise ValueError("invalid source download response")
    digest = hashlib.sha256(data).hexdigest()
    if route != f"/source/{digest}.tar.gz":
        raise ValueError("download hash differs from its link")
    verify_members(data, checkout)
    wrong = route.replace(digest, ("1" if digest[0] == "0" else "0") + digest[1:])
    try:
        with http.open(base + wrong, timeout=5):
            raise ValueError("incorrect source version returned a success response")
    except HTTPError as exc:
        if exc.code != 404:
            raise
    return data


def rebuild(data, directory):
    """Compile a verified download with a fresh Cargo target and no checkout or Git dependency."""
    directory.mkdir()
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
        # download() already compared every regular member to the release list.
        # Extract into a new directory; never preserve archive ownership.
        for member in archive:
            path = directory / member.name
            if path.resolve() != path or not path.is_relative_to(directory) or not member.isfile():
                raise ValueError(f"invalid rebuild input {member.name}")
            path.parent.mkdir(parents=True, exist_ok=True)
            with path.open("xb") as output:
                output.write(archive.extractfile(member).read())
            path.chmod(member.mode)
    root = directory / "parrot-websearch"
    target = directory / "target"
    subprocess.run(["cargo", "build", "--locked", "-p", "websearch"], check=True, cwd=root,
                   env=dict(os.environ, CARGO_TARGET_DIR=str(target)))
    return target / "debug/websearch"
