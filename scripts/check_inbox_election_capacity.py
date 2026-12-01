#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Process fixture for large_managed_cohort_recovers_from_committed_receipt_digests."""

import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys


def command(argv, *, failure=None, data=None):
    result = subprocess.run(argv, text=True, input=data, capture_output=True, timeout=85)
    if failure:
        assert result.returncode and failure in result.stderr, result
        return result.stderr
    assert result.returncode == 0, result
    return result.stdout.strip()


def receipt(argv, prefix):
    tag, payload = command(argv).split(" ", 1)
    assert tag == prefix, tag
    return json.loads(payload)


def write_manifest(path, node, directories):
    template = Path(__file__).resolve().parents[1] / "crates/parrot-app/examples/transactional-inbox.app.toml"
    header, components = template.read_text().split("[[components]]")
    component, config = components.split("[config_overlay.remote.node]")
    sections = ["[[components]]" + component.replace('"orders"', json.dumps(name)).replace(
        "/var/lib/parrot/warehouse/orders", str(directory)) for name, directory in directories.items()]
    path.write_text(header + "".join(sections) + "[config_overlay.remote.node]" +
                    config.replace('node_id = "warehouse"', f'node_id = "{node}"'))


def check_register(binary, root):
    def session(controller, data):
        return subprocess.run([binary, "inbox-authority", "--name", "boundary", "--group", "singleton-process",
            "--config", root/f"controller-{controller}.test.toml"], input=data, capture_output=True, text=True, timeout=75)
    value = '{"x":"' + "a" * (4096 - len('{"x":""}')) + '"}'
    first = session("a", value + "\n" + value + " \n")
    assert first.returncode and "exceeds Directory register capacity" in first.stderr, first
    hello, ack = map(json.loads, first.stdout.splitlines())
    assert hello["journal"] is None and ack["saved"] > 0
    second = session("b", '{}\n')
    assert second.returncode == 0, second
    recovered, new_ack = map(json.loads, second.stdout.splitlines())
    assert recovered["journal"] == json.loads(value) and recovered["epoch"] > hello["epoch"]
    assert new_ack["saved"] > ack["saved"]
    print("register: 4096 bytes committed; 4097 refused; new leader read original and committed again", flush=True)


def exercise(root, binary):
    check_register(binary, root)
    coordinator = Path(__file__).resolve().parents[1] / "tools/migrate_inbox_cohort.py"
    wrapper = root/"participant"
    wrapper.write_text("#!/usr/bin/env python3\nimport os, sys\nfrom pathlib import Path\n" +
        f"root = Path({str(root)!r})\n" +
        "if '--publish' in sys.argv and str(root/'second/target') in sys.argv and (root/'interrupt').exists():\n" +
        "    sys.exit('interrupted before second publication')\n" +
        f"os.execv({str(binary)!r}, [{str(binary)!r}, *sys.argv[1:]])\n")
    wrapper.chmod(0o700)
    plan = {}
    for node in ("first", "second"):
        work = root/node
        source, target = work/"origin", work/"target"
        source.mkdir()
        target.mkdir()
        members = ["orders"] + [f"orders{i}" for i in range(1, 10)]
        for directory in (source, target):
            write_manifest(work/(directory.name + ".toml"), node,
                           {m:directory/"live"/m for m in members})
        seed = work/"seed.toml"
        write_manifest(seed, node, {m:work/("source" if i == 0 else f"source{i}") for i,m in enumerate(members)})
        origin = [binary,"migrate-inbox-set","--manifest",work/"origin.toml","--directory",source]
        tickets = receipt([*origin, "--prepare"], "tickets")
        transfers = {}
        for member in members:
            reply = command([binary,"migrate-inbox","--manifest",seed,"--component",member,"--seal-for",tickets[member]])
            snapshot, seal = reply.splitlines()
            transfers[member] = dict(snapshot=snapshot.split(" ",1)[1],receipt=seal.split(" ",1)[1])
        file = work/"transfers.json"
        file.write_text(json.dumps(transfers))
        assert set(receipt([*origin,"--receive",file], "revisions").values()) == {1}
        plan[node] = dict(runner=str(wrapper),manifest=str(work/"target.toml"),directory=str(target),
                          transfers=str(file), source=dict(runner=str(wrapper),manifest=str(work/"origin.toml"),
                                                          directory=str(source)))
    plan_file = root/"plan.json"
    plan_file.write_text(json.dumps(plan))

    def operate(action, *, script=coordinator, who="b", failure=None):
        return command([sys.executable,script,action,"--plan",plan_file,"--directory-group","singleton-process",
                        "--election-name","large","--authority-runner",binary,
                        "--controller-config",root/f"controller-{who}.test.toml"], failure=failure)

    old = os.environ.get("PARROT_LEGACY_COHORT_SCRIPT")
    tickets = json.loads(operate("prepare", script=old or coordinator, who="a"))
    if old:
        operate("seal", script=old, who="a", failure="exceeds Directory register capacity")
        assert all((root/n/"origin/live").readlink() == Path("group.json") for n in plan)
        print("legacy coordinator failed the replicated commit after both sources were sealed", flush=True)
    exports = json.loads(operate("seal"))
    size = len(json.dumps(dict(exports=exports,tickets=tickets), separators=(",",":")).encode())
    assert size > 4096, size
    for node, files in exports.items():
        local = {}
        for member, item in files.items():
            dest = root/node/("upload-" + member)
            Path(item["snapshot"]).rename(dest)
            local[member] = {**item,"snapshot":str(dest)}
        Path(plan[node]["transfers"]).write_text(json.dumps(local))
    assert json.loads(operate("seal", who="a")) == exports
    alternate = root/"first/alternate.toml"
    write_manifest(alternate, "first", {"orders":root/"first/alternate"})
    snapshot, seal = command([binary, "migrate-inbox", "--manifest", alternate, "--component", "orders",
                              "--seal-for", tickets["first"]["orders"]]).splitlines()
    swapped = dict(snapshot=snapshot.split(" ",1)[1],receipt=seal.split(" ",1)[1])
    assert swapped["receipt"] != exports["first"]["orders"]["receipt"]
    file = Path(plan["first"]["transfers"])
    good = file.read_bytes()
    file.write_text(json.dumps({**json.loads(good),"orders":swapped}))
    operate("publish", failure="target transfers do not match committed source receipts")
    assert not list((root/"first/target/members").glob("*/inbox.state"))
    assert not (root/"first/target/live/orders").exists()
    file.write_bytes(good)
    print("alternate state 999 with same destination ticket refused before first member installation", flush=True)
    (root/"interrupt").touch()
    operate("publish", failure="interrupted before second publication")
    assert (root/"first/target/live/orders/inbox.state").is_file()
    assert not (root/"second/target/live/orders").exists()
    observed = json.loads(command([binary,"inbox-authority","--name","large","--group","singleton-process",
                                   "--config",root/"controller-a.test.toml"], data=""))["journal"]
    digest = lambda obj: hashlib.sha256(json.dumps(obj, sort_keys=True, separators=(",",":")).encode()).hexdigest()
    assert observed["format"] == 2 and observed["published"] == 1
    assert observed["tickets"] == digest(tickets) and observed["exports"] == digest(exports)
    header_size = len(json.dumps(observed,separators=(",",":")).encode())
    assert header_size < 4096
    for node in plan:
        Path(plan[node]["transfers"]).unlink()
        for file in (root/node).glob("upload-*"):
            file.unlink()
    state_file = root/"first/target/group.json"
    saved = state_file.read_bytes()
    altered = json.loads(saved)
    altered["received"]["orders"] = altered["tickets"]["orders"] + ":" + "0"*64
    state_file.write_text(json.dumps(altered))
    (root/"interrupt").unlink()
    operate("publish", who="a", failure="stage proofs do not match the replicated journal")
    assert not (root/"second/target/live/orders").exists()
    # Preserve the latest target fence installed by the unsuccessful attempt.
    repaired = json.loads(state_file.read_bytes())
    repaired["received"] = json.loads(saved)["received"]
    state_file.write_text(json.dumps(repaired))
    assert operate("publish").splitlines() == ["published second", "cohort published"]
    assert json.loads(operate("prepare", who="a")) == tickets
    print(f"20 inboxes; ticket/export JSON {size} bytes; committed header {header_size} bytes; sealed receipts recovered without snapshots; "
          "altered published member refused; second target resumed without transfer files", flush=True)


if __name__ == "__main__":
    exercise(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve())
