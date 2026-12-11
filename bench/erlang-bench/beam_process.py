# SPDX-License-Identifier: AGPL-3.0-only
"""Linux process evidence for a gateway and its deployed BEAM guest."""
import os
import re
from pathlib import Path


def memory(pid):
    fields = Path(f"/proc/{pid}/status").read_text()
    return {name: int(re.search(rf"^{name}:\s+(\d+) kB$", fields, re.M)[1]) for name in ("VmHWM", "VmRSS")}


def guest_process(snapshot):
    matches = []
    boot_path = os.fsencode(snapshot / "boot")
    for proc in Path("/proc").glob("[0-9]*"):
        try:
            if proc.joinpath("comm").read_text().strip() == "beam.smp" and boot_path in proc.joinpath("cmdline").read_bytes().split(b"\0"):
                matches.append(int(proc.name))
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue
    if len(matches) != 1:
        raise RuntimeError(f"expected one BEAM guest for {snapshot.name}, found {matches}")
    return matches[0]
