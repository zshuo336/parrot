#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Coordinate durable inbox publication across Unix hosts over SSH."""

import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile
import uuid


def unique_fields(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate field: {key}")
        result[key] = value
    return result


def read_plan(path):
    plan = json.loads(path.read_bytes(), object_pairs_hook=unique_fields)
    if not isinstance(plan, dict) or len(plan) < 2:
        raise ValueError("expected at least two named participants")
    if any("source" in p for p in plan.values()) and not all("source" in p for p in plan.values()):
        raise ValueError("source groups must cover the whole cohort")
    for name, peer in plan.items():
        validate_peer(name, peer, target=True)
        if "source" in peer:
            validate_peer(name, peer["source"], target=False)
    return dict(sorted(plan.items()))


def validate_peer(name, peer, target):
    required = {"runner", "manifest", "directory"}
    if target:
        required.add("transfers")
    if not name or not isinstance(peer, dict) or not required <= peer.keys():
        raise ValueError(f"{name}: missing participant configuration")
    allowed = required | {"host", "port"}
    if target:
        allowed.add("source")
    if peer.keys() - allowed:
        raise ValueError(f"{name}: unexpected participant field")
    if any(not isinstance(peer[k], str) or not os.path.isabs(peer[k]) for k in required):
        raise ValueError(f"{name}: runner and file paths must be absolute")
    if "host" in peer and not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.@:\[\]-]*", peer["host"]):
        raise ValueError(f"{name}: invalid SSH destination")
    if "port" in peer and ("host" not in peer or type(peer["port"]) != int or not 1 <= peer["port"] <= 65535):
        raise ValueError(f"{name}: invalid SSH port")


def validate_state(state, plan, digest):
    if state["plan"] != digest:
        raise ValueError("journal belongs to a different target plan")
    uuid.UUID(state["attempt"])
    tickets, decision, published = state["tickets"], state["decision"], state["published"]
    if tickets is not None and (not isinstance(tickets, dict) or tickets.keys() != plan.keys()):
        raise ValueError("journal tickets do not cover the target plan")
    if tickets is not None:
        for group in tickets.values():
            validate_tickets(group)
    managed = all("source" in peer for peer in plan.values())
    exports = state.get("exports")
    if exports is not None:
        if not managed or tickets is None or not isinstance(exports, dict) or exports.keys() != plan.keys():
            raise ValueError("incomplete source exports in journal")
        for name in plan:
            validate_export(name, exports[name], tickets[name])
    if managed and decision is not None and exports is None:
        raise ValueError("missing source exports for publication decision")
    if decision is not None and (tickets is None or not isinstance(decision, dict)
            or decision.keys() != plan.keys()
            or not all(isinstance(p, str) and re.fullmatch("[0-9a-f]{64}", p) for p in decision.values())):
        raise ValueError("incomplete or invalid publication decision")
    if (not isinstance(published, list) or published != list(plan)[:len(published)]
            or (published and decision is None)):
        raise ValueError("invalid publication acknowledgements")


def sync_dir(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def save(path, state):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as tmp:
        try:
            tmp.write(json.dumps(state, sort_keys=True).encode())
            tmp.flush()
            os.fsync(tmp.fileno())
            os.replace(tmp.name, path)
            sync_dir(path.parent)
        finally:
            Path(tmp.name).unlink(missing_ok=True)


def request(peer, member_id, flags, prefix, args, tickets=None):
    cmd = [peer["runner"], "migrate-inbox-set", "--manifest", peer["manifest"],
           "--directory", peer["directory"]]
    if member_id is not None:
        cmd.extend(["--cohort", member_id])
    cmd.extend(flags)
    if "host" in peer:
        ssh = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10"]
        if args.ssh_config:
            ssh += ["-F", str(args.ssh_config)]
        if "port" in peer:
            ssh += ["-p", str(peer["port"])]
        cmd = [*ssh, "--", peer["host"], shlex.join(cmd)]
    out = subprocess.run(cmd, input=json.dumps(tickets) if tickets is not None else "",
                         stdout=subprocess.PIPE,
                         check=True, text=True, timeout=args.timeout).stdout.splitlines()
    if len(out) != 1 or not out[0].startswith(prefix + " "):
        raise ValueError(f"expected {prefix} from {peer['directory']}")
    return out[0][len(prefix) + 1:]


def validate_tickets(group):
    if (not isinstance(group, dict) or not group
            or any(not key or not isinstance(t, str) or str(uuid.UUID(t)) != t for key, t in group.items())
            or len(set(group.values())) != len(group)):
        raise ValueError("invalid inbox group tickets")


def validate_export(name, files, tickets):
    if not isinstance(files, dict) or files.keys() != tickets.keys():
        raise ValueError(f"{name}: incomplete source transfer")
    for member, ticket in tickets.items():
        file = files[member]
        if (not isinstance(file, dict) or file.keys() != {"snapshot", "receipt"}
                or not isinstance(file["snapshot"], str) or not os.path.isabs(file["snapshot"])
                or not isinstance(file["receipt"], str)
                or not re.fullmatch(re.escape(ticket) + ":[0-9a-f]{64}", file["receipt"])):
            raise ValueError(f"{name}/{member}: invalid source transfer")


def seal_sources(plan, state, args):
    for name, peer in plan.items():
        tickets = state["tickets"][name]
        reply = request(peer["source"], None, ["--fence-for", "-"], "fenced", args, tickets)
        if json.loads(reply, object_pairs_hook=unique_fields) != tickets:
            raise ValueError(f"{name}: source fence receipt mismatch")
    exports = {}
    for name, peer in plan.items():
        tickets = state["tickets"][name]
        reply = request(peer["source"], None, ["--seal-for", "-"], "transfers", args, tickets)
        files = json.loads(reply, object_pairs_hook=unique_fields)
        validate_export(name, files, tickets)
        exports[name] = files
    return exports


def coordinate(args, plan):
    path = args.journal.resolve() / "cohort.json"
    digest = hashlib.sha256(json.dumps(plan, sort_keys=True).encode()).hexdigest()
    if path.exists():
        state = json.loads(path.read_bytes(), object_pairs_hook=unique_fields)
        validate_state(state, plan, digest)
    elif args.action == "prepare":
        state = dict(plan=digest, attempt=str(uuid.uuid4()), tickets=None, decision=None, published=[])
        save(path, state)
    else:
        raise ValueError("missing prepared cohort journal")
    # A process could have stopped between rename and directory fsync.
    sync_dir(path.parent)
    sync_dir(path.parent.parent)
    attempt = uuid.UUID(state["attempt"])
    member_ids = {name: str(uuid.uuid5(attempt, name)) for name in plan}
    if args.action == "prepare":
        if state["tickets"] is None:
            tickets = {}
            for name, peer in plan.items():
                reply = request(peer, member_ids[name], ["--prepare"], "tickets", args)
                tickets[name] = json.loads(reply, object_pairs_hook=unique_fields)
                validate_tickets(tickets[name])
            state["tickets"] = tickets
            save(path, state)
        print(json.dumps(state["tickets"], sort_keys=True))
        return
    if state["tickets"] is None:
        raise ValueError("finish preparing all participants first")
    managed = all("source" in peer for peer in plan.values())
    if args.action == "seal":
        if not managed:
            raise ValueError("seal requires a source group for every destination")
        if state.get("exports") is None:
            state["exports"] = seal_sources(plan, state, args)
            save(path, state)
        print(json.dumps(state["exports"], sort_keys=True))
        return
    if managed and state.get("exports") is None:
        raise ValueError("finish sealing all source groups first")
    if state["decision"] is None:
        decision = {}
        for name, peer in plan.items():
            proof = request(peer, member_ids[name], ["--stage", peer["transfers"]], "staged", args)
            if not re.fullmatch("[0-9a-f]{64}", proof):
                raise ValueError(f"{name}: invalid stage proof")
            decision[name] = proof
        state["decision"] = decision
        save(path, state)
    for name, peer in plan.items():
        if name in state["published"]:
            continue
        proof = state["decision"][name]
        if request(peer, member_ids[name], ["--publish", proof], "published", args) != proof:
            raise ValueError(f"{name}: publication receipt mismatch")
        state["published"].append(name)
        save(path, state)
        print(f"published {name}", flush=True)
    print("cohort published")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("prepare", "seal", "publish"))
    parser.add_argument("--plan", type=Path, required=True)
    parser.add_argument("--journal", type=Path, required=True, help="existing private directory")
    parser.add_argument("--ssh-config", type=Path, help="SSH configuration for remote participants")
    parser.add_argument("--timeout", type=int, default=120, help="seconds per participant command")
    args = parser.parse_args()
    plan = read_plan(args.plan)
    with (args.journal / "cohort.lock").open("a+b") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        coordinate(args, plan)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
