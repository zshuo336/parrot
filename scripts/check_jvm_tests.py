# SPDX-License-Identifier: AGPL-3.0-only
"""Run the full ScalaTest gate and verify fresh per-suite JUnit results."""
from pathlib import Path
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET


def verify(project, reports):
    # The JVM SDK names its test suites after their package path and *Spec.scala file.
    source = project / "src/test/scala"
    expected = {
        ".".join(path.relative_to(source).with_suffix("").parts)
        for path in source.rglob("*Spec.scala")
    }
    if not expected:
        raise ValueError(f"No ScalaTest suite sources found under {source}")

    executed = set()
    cases = 0
    for path in sorted(reports.glob("TEST-*.xml")):
        suite = ET.parse(path).getroot()
        name = suite.attrib["name"]
        tests = suite.findall("testcase")
        if (suite.tag != "testsuite" or len(tests) != int(suite.attrib["tests"])
                or any(int(suite.get(key, 0)) for key in ("failures", "errors", "skipped"))
                or any(case.find(tag) is not None for case in tests for tag in ("failure", "error", "skipped"))):
            raise ValueError(f"Incomplete or unsuccessful ScalaTest results in {path.name}")
        if tests:
            names = {case.attrib["name"] for case in tests}
            if len(names) != len(tests) or name in executed:
                raise ValueError(f"Duplicate ScalaTest results for {name}")
            executed.add(name)
            cases += len(tests)

    missing = sorted(expected - executed)
    if missing:
        raise ValueError("No successful tests reported for " + ", ".join(missing))
    print(f"ScalaTest verified {cases} cases in {len(executed)} suites")


def main(project):
    reports = project / "target/surefire-reports"
    reports.mkdir(parents=True, exist_ok=True)
    # Keep Maven's ordinary reports and verify an independent copy from this invocation.
    with tempfile.TemporaryDirectory(prefix="parrot-run-", dir=reports) as directory:
        fresh = Path(directory)
        subprocess.run(["mvn", "-q", "-s", "settings-central.xml",
                        f"-Dparrot.junitxml=.,{fresh.name}", "test"], cwd=project, check=True)
        verify(project, fresh)


if __name__ == "__main__":
    try:
        main(Path(sys.argv[1]).resolve())
    except (OSError, ET.ParseError, KeyError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
