#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Echo libtest --show-output and require named cases in its final success list."""
import argparse
import re
import sys

SUMMARY = re.compile(
    r"test result: ok\. (\d+) passed; 0 failed; 0 ignored; 0 measured; \d+ filtered out;.*"
)


def main(required, exact=False):
    pending = None
    successes = None
    summary = None
    for raw in sys.stdin:
        sys.stdout.write(raw)
        line = raw.rstrip("\r\n")
        if not line:
            continue
        summary = SUMMARY.fullmatch(line)
        if line == "successes:":
            # libtest prints captured output first, followed by the actual name list.
            pending = []
            successes = None
        elif line.startswith("test result:"):
            successes, pending = pending, None
        elif pending is not None:
            name = re.fullmatch(r"    (\S+)", line)
            if name:
                pending.append(name[1])
            else:
                pending = None

    if not summary or successes is None or len(set(successes)) != len(successes) or len(successes) != int(summary[1]):
        sys.exit("Missing or inconsistent final libtest success list")
    missing = set(required) - set(successes)
    if missing:
        sys.exit("Missing required libtest cases: " + ", ".join(sorted(missing)))
    unexpected = set(successes) - set(required)
    if exact and unexpected:
        sys.exit("Unexpected libtest cases: " + ", ".join(sorted(unexpected)))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exact", action="store_true", help="require exactly the requested cases")
    parser.add_argument("cases", nargs="+")
    args = parser.parse_args()
    main(args.cases, args.exact)
