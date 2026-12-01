#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Coordinate durable inbox publication across Unix hosts over SSH."""

import argparse
from contextlib import contextmanager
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


def receipt_digest(value):
    if value is None or isinstance(value, str):
        return value
    return hashlib.sha256(json.dumps(value, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


def compact_journal(state):
    return dict(format=2, plan=state["plan"], attempt=state["attempt"], published=len(state["published"]),
                **{key: receipt_digest(state.get(key)) for key in ("tickets", "exports", "decision")})


def restore_header(header, plan, digest):
    if (set(header) != {"format", "plan", "attempt", "published", "tickets", "exports", "decision"}
            or type(header["format"]) is not int or header["format"] != 2 or header["plan"] != digest):
        raise ValueError("invalid compact journal version or target plan")
    uuid.UUID(header["attempt"])
    for key in ("tickets", "exports", "decision"):
        value = header[key]
        if value is not None and (not isinstance(value, str) or not re.fullmatch("[0-9a-f]{64}", value)):
            raise ValueError(f"invalid {key} digest")
    managed = all("source" in peer for peer in plan.values())
    if ((header["exports"] and (not managed or not header["tickets"]))
            or (header["decision"] and (not header["tickets"] or (managed and not header["exports"])))):
        raise ValueError("incomplete compact journal decision")
    count = header["published"]
    if type(count) is not int or not 0 <= count <= len(plan) or (count and not header["decision"]):
        raise ValueError("invalid publication acknowledgements")
    return {**header, "published": list(plan)[:count]}


def verify_receipts(saved, actual, kind):
    if receipt_digest(actual) != saved:
        raise ValueError(f"{kind} do not match the replicated journal")


def confirm_compact_receipts(state, header, previous, plan, args):
    # A successful Raft commit must never refer to data a successor cannot
    # read. Only newly committed digests need participant round trips.
    changed = {key for key in ("tickets", "exports", "decision")
               if header[key] is not None and header[key] != previous.get(key)}
    for name, peer in plan.items():
        member = str(uuid.uuid5(uuid.UUID(state["attempt"]), name))
        if "tickets" in changed:
            reply = request(peer, member, ["--tickets"], "tickets", args)
            if json.loads(reply, object_pairs_hook=unique_fields) != state["tickets"][name]:
                raise ValueError(f"{name}: target tickets changed before journal commit")
        if "exports" in changed:
            # An older source may only have the inline Raft copy after upload.
            files = state["exports"][name]
            reply = request(peer["source"], member, ["--remember-transfers"], "remembered", args, files)
            if json.loads(reply, object_pairs_hook=unique_fields) != files:
                raise ValueError(f"{name}: source export acknowledgement mismatch")
        if "decision" in changed:
            if request(peer, member, ["--stage-proof"], "staged", args) != state["decision"][name]:
                raise ValueError(f"{name}: target stage proof changed before journal commit")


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
    if args.epoch is not None:
        cmd.extend(["--epoch", str(args.epoch)])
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


def seal_sources(plan, state, args, member_ids):
    for name, peer in plan.items():
        tickets = state["tickets"][name]
        reply = request(peer["source"], member_ids[name] if args.epoch else None, ["--fence-for", "-"], "fenced", args, tickets)
        if json.loads(reply, object_pairs_hook=unique_fields) != tickets:
            raise ValueError(f"{name}: source fence receipt mismatch")
    exports = {}
    for name, peer in plan.items():
        tickets = state["tickets"][name]
        reply = request(peer["source"], member_ids[name] if args.epoch else None, ["--seal-for", "-"], "transfers", args, tickets)
        files = json.loads(reply, object_pairs_hook=unique_fields)
        validate_export(name, files, tickets)
        exports[name] = files
    return exports


@contextmanager
def journal_session(args, plan):
    if args.journal:
        path = args.journal.resolve() / "cohort.json"
        with (path.parent / "cohort.lock").open("a+b") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            sync_dir(path.parent)
            sync_dir(path.parent.parent)
            state = json.loads(path.read_bytes(), object_pairs_hook=unique_fields) if path.exists() else None
            yield state, lambda state: save(path, state)
        return
    cmd = [args.authority_runner, "inbox-authority", "--config", args.controller_config,
           "--group", args.directory_group, "--name", args.election_name]
    with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as child:
        try:
            hello = json.loads(child.stdout.readline())
            args.epoch = hello["epoch"]
            if type(args.epoch) is not int or args.epoch <= 0:
                raise ValueError("invalid election epoch")
            previous = hello["journal"] if isinstance(hello["journal"], dict) and "format" in hello["journal"] else {}
            capacity = hello.get("max_value_bytes", 4096)
            if type(capacity) is not int or capacity <= 0:
                raise ValueError("invalid Directory register capacity")
            def commit(state):
                nonlocal previous
                line = None if previous else json.dumps(state, separators=(",", ":"))
                if line is None or len(line.encode()) > capacity:
                    header = compact_journal(state)
                    confirm_compact_receipts(state, header, previous, plan, args)
                    line = json.dumps(header, separators=(",", ":"))
                    previous = header
                if len(line.encode()) > capacity:
                    raise ValueError("compact journal exceeds Directory register capacity")
                child.stdin.write(line + "\n")
                child.stdin.flush()
                ack = json.loads(child.stdout.readline())
                if type(ack.get("saved")) != int or ack["saved"] <= 0:
                    raise ValueError("missing replicated journal acknowledgement")
            yield hello["journal"], commit
        finally:
            child.stdin.close()
            if child.poll() is None:
                child.terminate()


def coordinate(args, plan, state, commit):
    digest = hashlib.sha256(json.dumps(plan, sort_keys=True).encode()).hexdigest()
    if args.epoch and state is not None and "format" in state:
        state = restore_header(state, plan, digest)
    elif state is not None:
        validate_state(state, plan, digest)
    elif args.action == "prepare":
        state = dict(plan=digest, attempt=str(uuid.uuid4()), tickets=None, decision=None, published=[])
        commit(state)
    else:
        raise ValueError("missing prepared cohort journal")
    attempt = uuid.UUID(state["attempt"])
    member_ids = {name: str(uuid.uuid5(attempt, name)) for name in plan}
    if args.epoch:
        for name, peer in plan.items():
            claims = [(peer, "--claim-target")]
            if "source" in peer:
                claims.append((peer["source"], "--claim-source"))
            for endpoint, flag in claims:
                if request(endpoint, member_ids[name], [flag], "claimed", args) != str(args.epoch):
                    raise ValueError(f"{name}: missing controller fence acknowledgement")
    saved_tickets = state["tickets"]
    needs_exports = args.action == "seal" or (args.action == "publish" and state["decision"] is None)
    prepare = args.action == "prepare" and saved_tickets is None
    recover_tickets = isinstance(saved_tickets, str) and (args.action == "prepare" or
        (needs_exports and (args.action == "seal" or state.get("exports") is not None)))
    if prepare or recover_tickets:
        tickets = {}
        for name, peer in plan.items():
            reply = request(peer, member_ids[name], ["--prepare" if prepare else "--tickets"], "tickets", args)
            tickets[name] = json.loads(reply, object_pairs_hook=unique_fields)
            validate_tickets(tickets[name])
        if recover_tickets:
            verify_receipts(saved_tickets, tickets, "participant tickets")
        state["tickets"] = tickets
        if prepare:
            commit(state)
    if args.action == "prepare":
        print(json.dumps(state["tickets"], sort_keys=True))
        return
    if state["tickets"] is None:
        raise ValueError("finish preparing all participants first")
    managed = all("source" in peer for peer in plan.values())
    exports = state.get("exports")
    if needs_exports and isinstance(exports, str):
        records = {}
        for name, peer in plan.items():
            reply = request(peer["source"], member_ids[name], ["--sealed-transfers"], "transfers", args)
            records[name] = json.loads(reply, object_pairs_hook=unique_fields)
            validate_export(name, records[name], state["tickets"][name])
        verify_receipts(exports, records, "source exports")
        state["exports"] = records
    if args.action == "seal":
        if not managed:
            raise ValueError("seal requires a source group for every destination")
        if exports is None:
            state["exports"] = seal_sources(plan, state, args, member_ids)
            commit(state)
        print(json.dumps(state["exports"], sort_keys=True))
        return
    if managed and state.get("exports") is None:
        raise ValueError("finish sealing all source groups first")
    saved_decision = state["decision"]
    if saved_decision is None or (isinstance(saved_decision, str) and len(state["published"]) < len(plan)):
        decision = {}
        for name, peer in plan.items():
            flags = ["--stage", peer["transfers"]] if saved_decision is None else ["--stage-proof"]
            expected = None
            if managed and saved_decision is None:
                flags = ["--stage-sealed", peer["transfers"]]
                expected = {key: item["receipt"] for key, item in state["exports"][name].items()}
            proof = request(peer, member_ids[name], flags, "staged", args, expected)
            if not re.fullmatch("[0-9a-f]{64}", proof):
                raise ValueError(f"{name}: invalid stage proof")
            decision[name] = proof
        state["decision"] = decision
        if saved_decision is None:
            commit(state)
        else:
            verify_receipts(saved_decision, decision, "participant stage proofs")
    for name, peer in plan.items():
        if name in state["published"]:
            continue
        proof = state["decision"][name]
        if request(peer, member_ids[name], ["--publish", proof], "published", args) != proof:
            raise ValueError(f"{name}: publication receipt mismatch")
        state["published"].append(name)
        commit(state)
        print(f"published {name}", flush=True)
    print("cohort published")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("prepare", "seal", "publish"))
    parser.add_argument("--plan", type=Path, required=True)
    backend = parser.add_mutually_exclusive_group(required=True)
    backend.add_argument("--journal", type=Path, help="existing private directory")
    backend.add_argument("--controller-config", type=Path, help="mTLS controller with Directory voters as seeds")
    parser.add_argument("--directory-group")
    parser.add_argument("--election-name", help="unique immutable migration name shared by candidates")
    parser.add_argument("--authority-runner", default="parrot-app")
    parser.add_argument("--ssh-config", type=Path, help="SSH configuration for remote participants")
    parser.add_argument("--timeout", type=int, default=120, help="seconds per participant command")
    args = parser.parse_args()
    args.epoch = None
    if args.controller_config and not (args.directory_group and args.election_name):
        parser.error("elected operation requires --directory-group and --election-name")
    plan = read_plan(args.plan)
    with journal_session(args, plan) as (state, commit):
        coordinate(args, plan, state, commit)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
