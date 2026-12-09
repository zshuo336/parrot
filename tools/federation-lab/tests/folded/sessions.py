# SPDX-License-Identifier: AGPL-3.0-only
"""Check the physical TCP graph of a folded Compose deployment on Linux."""
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from ipaddress import IPv6Address, ip_address
from itertools import combinations, repeat
import json
from pathlib import Path
import secrets
import struct
import subprocess
import sys
import time


INSPECT = r"""
set -eu
for proc in /proc/[0-9]*; do
  IFS= read -r comm <"$proc/comm" 2>/dev/null || continue
  [[ $comm == parrot-node ]] || continue
  # The healthcheck briefly runs a second executable with the same identity.
  node=''
  health=0
  while IFS= read -r -d '' entry; do
    case "$entry" in
      PARROT_HEALTHCHECK=1) health=1 ;;
      PARROT_NODE_ID=*) node=${entry#*=} ;;
    esac
  done <"$proc/environ" || continue
  [[ $health == 0 && -n $node ]] || continue
  printf 'node %s\n' "$node"
  for fd in "$proc"/fd/*; do
    [[ -S $fd ]] || continue
    while read -r key value; do
      if [[ $key == ino: ]]; then
        printf 'fd %s %s\n' "$node" "$value"
        break
      fi
    done <"$proc/fdinfo/${fd##*/}" || continue
  done
done
tables=(/proc/net/tcp)
if [[ -e /proc/net/tcp6 ]]; then tables+=(/proc/net/tcp6); fi
awk '$4=="01" { print "tcp", $10, $2, $3 }' "${tables[@]}"
"""


def endpoint(encoded, namespace):
    # /proc/net/tcp{,6} prints each network address as native-endian u32 words.
    raw, port = encoded.split(":")
    packed = b"".join(struct.pack("=I", int(raw[i:i + 8], 16)) for i in range(0, len(raw), 8))
    address = ip_address(packed)
    if isinstance(address, IPv6Address) and address.ipv4_mapped is not None:
        address = address.ipv4_mapped
    return (namespace if address.is_loopback else "", address.packed, int(port, 16))


def connected_node_pairs(sockets):
    return Counter(tuple(sorted((node, sockets[b, a]))) for (a, b), node in sockets.items()
                   if a < b and (b, a) in sockets)


def time_left(deadline):
    if deadline is None:
        return None
    seconds = deadline - time.monotonic()
    if seconds <= 0:
        raise TimeoutError("session inventory deadline expired")
    return seconds


def inspect(cid, deadline=None):
    records = subprocess.check_output(["docker", "exec", cid, "bash", "-c", INSPECT],
                                      text=True, timeout=time_left(deadline)).splitlines()
    return parse_capture(cid, records)


def parse_capture(cid, records):
    nodes = []
    owners = {}
    sockets = {}
    for row in records:
        fields = row.split()
        if fields[0] == "node":
            nodes.append(fields[1])
        elif fields[0] == "fd":
            owners[fields[2]] = fields[1]
        elif fields[0] == "tcp" and fields[1] in owners:
            sockets[endpoint(fields[2], cid), endpoint(fields[3], cid)] = owners[fields[1]]
    return nodes, sockets


class HealthcheckCapture:
    """Collect the same procfs records inside each service on its next healthcheck."""

    def __init__(self, root, services):
        self.control = root / "session-control"
        self.control.mkdir()
        self.control.chmod(0o755)
        responses = root / "session-responses"
        responses.mkdir()
        self.files = {}
        self.container_ids = {}
        overrides = {}
        inspect_script = self.control / "inspect.sh"
        inspect_script.write_text("# SPDX-License-Identifier: AGPL-3.0-only\n" + INSPECT)
        inspect_script.chmod(0o644)
        script = self.control / "health.sh"
        script.write_text('''# SPDX-License-Identifier: AGPL-3.0-only
set -eu
[[ -f /run/parrot-lab/request ]] || exec "$@"
"$@"
IFS= read -r round </run/parrot-lab/request || exit 0
reply=/run/parrot-lab-response
end="end $round $HOSTNAME"
[[ $(tail -n 1 "$reply") != "$end" ]] || exit 0
bash /run/parrot-lab/inspect.sh > "$reply" && printf '%s\\n' "$end" >> "$reply"
exit 0
''')
        script.chmod(0o644)
        for service, config in services.items():
            command = config["healthcheck"]["test"]
            if command[0] != "CMD":
                raise ValueError(f"expected an exec-form healthcheck for {service}")
            reply = responses / service
            reply.touch(exist_ok=False)
            # Host and container can have different UIDs. Only this service gets
            # the file, and the host's temporary deployment directory is private.
            reply.chmod(0o666)
            self.files[service] = reply
            overrides[service] = {
                "healthcheck": {"test": ["CMD", "bash", "/run/parrot-lab/health.sh", *command[1:]]},
                "volumes": [
                    {"type": "bind", "source": str(self.control).replace("$", "$$"),
                     "target": "/run/parrot-lab", "read_only": True},
                    {"type": "bind", "source": str(reply).replace("$", "$$"),
                     "target": "/run/parrot-lab-response"},
                ],
            }
        self.override = root / "session-capture.json"
        self.override.write_text(json.dumps({"services": overrides}))

    def collect(self, project, deadline):
        self.container_ids.clear()
        if deadline is None:
            deadline = time.monotonic() + 60
        request = self.control / "request"
        round_id = secrets.token_hex(16)
        staging = self.control / "next"
        staging.write_text(round_id + "\n")
        staging.chmod(0o644)
        staging.replace(request)
        try:
            listing = subprocess.check_output([
                "docker", "ps", "--no-trunc", "--filter", f"label=com.docker.compose.project={project}",
                "--format", '{{.ID}} {{.Label "com.docker.compose.service"}}',
            ], text=True, timeout=time_left(deadline))
            containers = {}
            for row in listing.splitlines():
                cid, service = row.split()
                if service in containers:
                    raise RuntimeError(f"duplicate running service {service}")
                containers[service] = cid
            if containers.keys() != self.files.keys():
                raise RuntimeError("running services differ from the session capture plan")
            pending = dict(containers)
            while pending:
                time_left(deadline)
                for service, cid in list(pending.items()):
                    # A healthcheck runs once at a time per container. The final
                    # line commits this round and identifies the producing container.
                    marker = f"end {round_id} {cid[:12]}\n".encode()
                    with self.files[service].open("rb") as reply:
                        if reply.seek(0, 2) < len(marker):
                            continue
                        reply.seek(-len(marker), 2)
                        if reply.read() != marker:
                            continue
                        reply.seek(0)
                        records = reply.read().decode().splitlines()
                    yield parse_capture(cid, records[:-1])
                    del pending[service]
                if pending:
                    time.sleep(min(0.1, time_left(deadline)))
            self.container_ids = containers
        finally:
            request.unlink()


def verify(project, compose_file, realm, clusters, nodes_per_cluster, *, deadline=None, capture=None):
    expected = [[f"{realm}-c{c}-n{n}" for n in range(nodes_per_cluster)] for c in range(clusters)]
    required = {tuple(sorted(pair)) for pair in combinations([group[0] for group in expected], 2)}
    for group in expected:
        required.update(tuple(sorted((group[0], node))) for node in group[1:])
    nodes = Counter()
    sockets = {}
    def accumulate(results):
        for members, endpoints in results:
            nodes.update(members)
            sockets.update(endpoints)

    if capture is None:
        cids = subprocess.check_output(["docker", "compose", "-p", project, "-f", compose_file,
                                        "ps", "-q"], text=True, timeout=time_left(deadline)).split()
        with ThreadPoolExecutor(max_workers=8) as pool:
            accumulate(pool.map(inspect, cids, repeat(deadline)))
    else:
        accumulate(capture.collect(project, deadline))
    pairs = connected_node_pairs(sockets)
    if nodes != Counter(n for group in expected for n in group):
        raise RuntimeError(f"unexpected standard Node processes: {nodes}")
    if pairs != Counter(required):
        raise RuntimeError(f"missing sessions={Counter(required) - pairs}, extra={pairs - Counter(required)}")
    time_left(deadline)
    print("established_node_pairs=" + json.dumps(sorted(pairs)), flush=True)


if __name__ == "__main__":
    project, file, *dimensions = sys.argv[1:]
    realm, clusters, nodes = dimensions or ("fold", 2, 3)
    verify(project, file, realm, int(clusters), int(nodes))
