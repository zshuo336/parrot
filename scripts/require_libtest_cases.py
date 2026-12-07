#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Echo libtest --show-output and require named cases in its final success list."""
import re
import sys

SUMMARY = re.compile(
    r"test result: ok\. (\d+) passed; 0 failed; 0 ignored; 0 measured; \d+ filtered out;.*"
)


def main(required):
    successes = []
    collecting = False
    summary = None
    for raw in sys.stdin:
        sys.stdout.write(raw)
        line = raw.rstrip("\r\n")
        if line == "successes:":
            # libtest prints captured output first, followed by the actual name list.
            successes = []
            collecting = True
            summary = None
        elif line.startswith("test result:"):
            summary = SUMMARY.fullmatch(line)
            collecting = False
        elif collecting:
            name = re.fullmatch(r"    (\S+)", line)
            if name:
                successes.append(name[1])
            else:
                collecting = False

    if not summary or len(set(successes)) != len(successes) or len(successes) != int(summary[1]):
        sys.exit("Missing or inconsistent final libtest success list")
    missing = set(required) - set(successes)
    if missing:
        sys.exit("Missing required libtest cases: " + ", ".join(sorted(missing)))


if __name__ == "__main__":
    if not sys.argv[1:]:
        sys.exit("Expected at least one required case name")
    main(sys.argv[1:])
