# SPDX-License-Identifier: AGPL-3.0-only
"""Check the physical TCP graph of a folded Compose deployment on Linux."""
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from ipaddress import IPv6Address, ip_address
from itertools import combinations, repeat
import json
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


def verify(project, compose_file, realm, clusters, nodes_per_cluster, *, deadline=None):
    cids = subprocess.check_output(["docker", "compose", "-p", project, "-f", compose_file,
                                    "ps", "-q"], text=True, timeout=time_left(deadline)).split()
    expected = [[f"{realm}-c{c}-n{n}" for n in range(nodes_per_cluster)] for c in range(clusters)]
    required = {tuple(sorted(pair)) for pair in combinations([group[0] for group in expected], 2)}
    for group in expected:
        required.update(tuple(sorted((group[0], node))) for node in group[1:])
    nodes = Counter()
    sockets = {}
    with ThreadPoolExecutor(max_workers=8) as pool:
        for members, endpoints in pool.map(inspect, cids, repeat(deadline)):
            nodes.update(members)
            sockets.update(endpoints)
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
