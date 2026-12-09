# SPDX-License-Identifier: AGPL-3.0-only
"""Check the physical TCP graph of a folded Compose deployment on Linux."""
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from itertools import combinations
import json
import subprocess
import sys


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
awk '$4=="01" { print "tcp", $10, $2, $3 }' /proc/net/tcp /proc/net/tcp6
"""


def inspect(cid):
    records = subprocess.check_output(["docker", "exec", cid, "bash", "-c", INSPECT],
                                      text=True).splitlines()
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
            sockets[fields[2], fields[3]] = owners[fields[1]]
    return nodes, sockets


def verify(project, compose_file, realm, clusters, nodes_per_cluster):
    cids = subprocess.check_output(["docker", "compose", "-p", project, "-f", compose_file,
                                    "ps", "-q"], text=True).split()
    expected = [[f"{realm}-c{c}-n{n}" for n in range(nodes_per_cluster)] for c in range(clusters)]
    required = {tuple(sorted(pair)) for pair in combinations([group[0] for group in expected], 2)}
    for group in expected:
        required.update(tuple(sorted((group[0], node))) for node in group[1:])
    nodes = Counter()
    sockets = {}
    with ThreadPoolExecutor(max_workers=8) as pool:
        for members, endpoints in pool.map(inspect, cids):
            nodes.update(members)
            sockets.update(endpoints)
    pairs = Counter(tuple(sorted((node, sockets[b, a]))) for (a, b), node in sockets.items()
                    if a < b and (b, a) in sockets)
    if nodes != Counter(n for group in expected for n in group):
        raise RuntimeError(f"unexpected standard Node processes: {nodes}")
    if pairs != Counter(required):
        raise RuntimeError(f"missing sessions={Counter(required) - pairs}, extra={pairs - Counter(required)}")
    print("established_node_pairs=" + json.dumps(sorted(pairs)), flush=True)


if __name__ == "__main__":
    project, file, *dimensions = sys.argv[1:]
    realm, clusters, nodes = dimensions or ("fold", 2, 3)
    verify(project, file, realm, int(clusters), int(nodes))
