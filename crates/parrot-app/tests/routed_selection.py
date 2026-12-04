# SPDX-License-Identifier: AGPL-3.0-only
"""Select one protected actor from a Hub shared by multiple live applications."""
import copy
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

from live_wire_protection import TYPE, application
from routed_host_cli import host, manifest
from routed_replay_cli import certificates


def add_other(path):
    with path.open("a") as f:
        f.write("\n[[components]]\nname='other'\nengine='parrot'\n"
                "artifact={ Props={ factory='example.replay-counter' } }\n[components.config]\n"
                f"journal={json.dumps(str(path.parent/'other.log'))}\n")


def invoke(binary, *args, error=None):
    result = subprocess.run([binary, *args], capture_output=True, text=True, timeout=20)
    if error is None:
        assert result.returncode == 0, result.stderr
    else:
        assert result.returncode != 0 and error in result.stderr, result.stderr
    return result.stdout


def run(stock, app, root):
    certificates(root, ("second.test",))
    keys = {name: root / (name+".key") for name in ("counter", "other")}
    for key in keys.values():
        key.write_bytes(os.urandom(32))
    capture = root / "hub.jsonl"
    hub = manifest(root, "hub.test", "tcp")
    with host(app, hub, "--record", capture) as (addr, _):
        seed = "tcp://hub.test@" + addr
        source = manifest(root, "source.test", "tcp", seed)
        second = manifest(root, "second.test", "tcp", seed)
        target = manifest(root, "target.test", "tcp", seed)
        add_other(target)
        flags = [arg for name,key in keys.items() for arg in ("--routed-component", name, "source.test", key)]
        with host(app, target, *flags):
            def call(name, mode, hex_payload, origin=source, error=None):
                return invoke(stock,"routed-call",origin,"hub.test","parrot://target.test/user/"+name,
                              keys[name],mode,TYPE,hex_payload,error=error)

            assert json.loads(call("counter","tell","04")) == {"completed":True}
            assert json.loads(call("other","tell","14")) == {"completed":True}
            normal = root/"normal.jsonl"
            invoke(app,"capture",normal)
            invoke(app,"replay","--manifest",source,"--remote-node","hub.test","--target-node","capture-server",
                   "--input",normal,"--report",root/"hub-report.json")
            call("counter","ask","0e",second,error="Wire")
            assert json.loads(call("counter","ask","06"))["payload_hex"] == "0a"
            assert json.loads(call("other","ask","28"))["payload_hex"] == "3c"
    rows = [json.loads(line) for line in capture.read_bytes().splitlines()]
    assert rows[-1]["end"]["complete"] and rows[-1]["end"]["stats"]["lost"] == 0
    assert (hub.parent/"actor.log").read_text().splitlines() == [
        "started","handling 2","value 2","handling 3","value 5","handling 4","value 9","stopped","disposed"]
    ledgers = {"counter":"actor.log", "other":"other.log"}
    evidence = os.getenv("PARROT_ROUTED_SELECTION_EVIDENCE")
    if evidence:
        Path(evidence).mkdir()
        shutil.copyfile(capture,Path(evidence)/"hub.jsonl")
        shutil.copyfile(hub.parent/"actor.log",Path(evidence)/"hub-ordinary.log")
        for name,file in ledgers.items():
            shutil.copyfile(target.parent/file,Path(evidence)/(name+"-online.log"))

    def replay(name, actor, direction, *, path=capture, key=None, error=None, strict=False):
        fresh = application(root/name, "fresh")
        add_other(fresh)
        report = fresh.parent/"report.json"
        invoke(app,"replay","--manifest",fresh,"--input",path,"--report",report,"--direction",direction,
               "--routed-wire" if strict else "--select-routed-wire","hub.test","source.test",
               "parrot://target.test/user/"+actor, key or keys[actor],error=error)
        if error is not None:
            assert not report.exists() and all(not (fresh.parent/f).exists() for f in ledgers.values())
            print(name, "rejected before actor startup")
            return
        data=json.loads(report.read_text())
        assert data["status"]=="succeeded" and data["delivered"]==2
        assert [(r["type_key"],r["payload_hex"]) for r in data["replies"]] == [
            ("parrot:completion#v1",""),(TYPE,"0a" if actor=="counter" else "3c")]
        for component,file in ledgers.items():
            ledger=(fresh.parent/file).read_text()
            if component==actor:
                assert ledger==(target.parent/file).read_text()
            else:
                assert ledger.splitlines()==["started","stopped","disposed"]
            if evidence:
                (Path(evidence)/(name+"-"+component+".log")).write_text(ledger)
        if evidence:
            shutil.copyfile(report,Path(evidence)/(name+".json"))
        print(name,"matched online ledger; unselected actor received zero calls")

    replay("strict","counter","rx",strict=True,error="unexpected")
    for name in keys:
        for direction in ("rx","tx"):
            replay(name+"-"+direction,name,direction)
    replay("wrong-key","counter","rx",key=keys["other"],error="auth")

    # Omit the last selected forward and its correlated reply while retaining
    # unrelated later exchanges and internally consistent recording counts.
    frames = [row["frame"] for row in rows if "frame" in row]
    request = next(f for f in reversed(frames) if f["frame_type"]==16 and f["dir"]=="tx"
                   and f["path"]=="parrot://target.test/user/counter" and f["wire"]["peer_node"]=="target.test")
    reply = next(f for f in frames if f["seq"]>request["seq"] and f["dir"]=="rx" and f["frame_type"]==17
                 and f["cid"]==request["cid"] and f["wire"]["connection"]==request["wire"]["connection"])
    omit={request["seq"],reply["seq"]}
    trimmed=[copy.deepcopy(row) for row in rows if row.get("frame",{}).get("seq") not in omit]
    for seq,row in enumerate(trimmed[1:-1],start=frames[0]["seq"]):
        row["frame"]["seq"]=seq
    end=trimmed[-1]["end"]
    end["written"]-=2
    for field in ("observed","queued"):
        end["stats"][field]-=2
    path=root/"missing.jsonl"
    path.write_text("".join(json.dumps(r)+"\n" for r in trimmed))
    replay("missing-leg","counter","tx",path=path,error="missing forwarded")


if __name__=="__main__":
    if not __debug__:
        raise RuntimeError("Python assertions required")
    with tempfile.TemporaryDirectory() as temp:
        run(Path(sys.argv[1]).resolve(),Path(sys.argv[2]).resolve(),Path(temp))
