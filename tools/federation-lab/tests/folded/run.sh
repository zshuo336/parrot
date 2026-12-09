#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
set -euo pipefail
umask 077
# Usage: run.sh /absolute/path/to/federation-lab tested-node-image
if [[ $# != 2 ]]; then echo "usage: $0 federation-lab node-image" >&2; exit 2; fi
generator=$(realpath "$1")
here=$(cd "$(dirname "$0")" && pwd)
export PARROT_NODE_IMAGE="$2"
docker image inspect --format 'image={{.Id}}' "$PARROT_NODE_IMAGE"
python3 "$here/supervision.py" "$PARROT_NODE_IMAGE"
run=$(mktemp -d)
project="parrot-fold-$(basename "$run" | tr '[:upper:].' '[:lower:]-')"
compose=(docker compose -p "$project" -f compose.json)
clean() {
  rc=$?
  trap - EXIT
  if [[ -f compose.json ]]; then
    "${compose[@]}" logs --no-color --tail 60 || true
    "${compose[@]}" down --timeout 12 || rc=1
  fi
  rm -rf -- "$run"
  exit "$rc"
}
cd "$run"
trap clean EXIT
"$generator" composegen --realm fold --clusters 2 --nodes-per-cluster 3 --fold 2 --node-configs ./profiles --out compose.json
openssl req -x509 -nodes -newkey ec -pkeyopt ec_paramgen_curve:P-256 -subj /CN=fold-test-ca -days 1 -keyout ca.key -out ca.pem 2>/dev/null
issue() {
  local id=$1 profile=$2 role=$3
  mkdir -p "$profile"
  local subject="/CN=$id"
  if [[ $role == hub ]]; then subject="$subject/OU=parrot-role:hub"; fi
  openssl req -new -nodes -newkey ec -pkeyopt ec_paramgen_curve:P-256 -subj "$subject" -keyout "$profile/key.pem" -out "$profile/csr" 2>/dev/null
  printf 'subjectAltName=DNS:%s\nextendedKeyUsage=serverAuth,clientAuth\nbasicConstraints=CA:FALSE\n' "$id" >"$profile/ext"
  openssl x509 -req -in "$profile/csr" -CA ca.pem -CAkey ca.key -CAcreateserial -days 1 -extfile "$profile/ext" -out "$profile/cert.pem" 2>/dev/null
  cp ca.pem "$profile/ca.pem"
  printf "[remote.node]\nnode_id='%s'\n[remote.security]\nmode='mtls'\nadmin_nodes=['fold-probe']\ncert_path='cert.pem'\nkey_path='key.pem'\nca_path='ca.pem'\n" "$id" >"$profile/node.toml"
  rm "$profile/csr" "$profile/ext"
  chmod 755 "$profile"
  chmod 444 "$profile"/*.pem "$profile"/node.toml
}
for c in 0 1; do
  for n in 0 1 2; do
    role=normal; if (( n==0 )); then role=hub; fi
    issue "fold-c$c-n$n" "profiles/fold-c$c-n$n" "$role"
  done
done
issue fold-probe client normal
"${compose[@]}" up -d --no-build --pull never --wait --wait-timeout 75
"${compose[@]}" ps
for service in fold-c0-n0 fold-c0-n1 fold-c1-n0 fold-c1-n1; do
  id=$("${compose[@]}" ps -q "$service")
  count=$(docker top "$id" -eo pid,comm | awk '$2=="parrot-node"{n++} END{print n+0}')
  expected=1; [[ "$service" != *n0 ]] || expected=2
  test "$count" -eq "$expected"
  echo "$service standard_processes=$count"
done
python3 "$here/sessions.py" "$project" compose.json
probe() {
 docker run --rm --network "${project}_default" -v "$run/client:/client:ro" -w /client --entrypoint /usr/local/bin/parrot-probe "$PARROT_NODE_IMAGE" --config=/client/node.toml --smoke "$@"
}
probe fold-c0-n0=fold-c0-n0:9801 fold-c0-n1=fold-c0-n0:9802
probe fold-c0-n0=fold-c0-n0:9801 fold-c0-n2=fold-c0-n1:9801
probe fold-c0-n0=fold-c0-n0:9801 fold-c1-n0=fold-c1-n0:9801
probe --via=fold-c0-n0 fold-c0-n0=fold-c0-n0:9801 fold-c1-n1=fold-c1-n0:9802 fold-c1-n2=fold-c1-n1:9801
probe --via=fold-c1-n0 fold-c1-n0=fold-c1-n0:9801 fold-c0-n1=fold-c0-n0:9802 fold-c0-n2=fold-c0-n1:9801
if probe fold-c0-n2=fold-c0-n1:9801 fold-c1-n2=fold-c1-n1:9801 >worker-transit.log 2>&1; then
  echo "unexpected worker transit success" >&2
  exit 1
else
  code=$?
  cat worker-transit.log
  test "$code" -eq 1
  grep -F 'P2 cross-route fold-c0-n2 -> fold-c1-n2: remote error: Ok((RouteUnreachable' worker-transit.log
  echo "worker_transit_exit=$code"
fi
cid=$("${compose[@]}" ps -q fold-c0-n0)
docker exec "$cid" bash -ce 'for p in /proc/[0-9]*; do if [[ $(cat "$p/comm" 2>/dev/null) == parrot-node ]]; then kill -KILL "${p##*/}"; exit; fi; done; exit 1'
exit_code=$(timeout 20 docker wait "$cid")
test "$exit_code" -eq 137
echo "child_failure_container_exit=$exit_code"
for service in fold-c0-n1 fold-c1-n0 fold-c1-n1; do
  id=$("${compose[@]}" ps -q "$service"); docker stop -t 15 "$id" >/dev/null
  code=$(docker inspect --format '{{.State.ExitCode}}' "$id"); echo "$service orderly_exit=$code"; test "$code" -eq 0
done
