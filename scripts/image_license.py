# SPDX-License-Identifier: AGPL-3.0-only
"""Verify the Parrot license in a built runtime image by immutable image ID."""
import hashlib
from pathlib import Path


def verify_image_license(image_id, docker):
    label = docker("image", "inspect", "--format",
                   '{{index .Config.Labels "org.opencontainers.image.licenses"}}', image_id)
    if label.stdout.strip() != "AGPL-3.0-only":
        raise RuntimeError(f"{image_id} has an incorrect Parrot license label: {label.stdout.strip()!r}")

    path = "/usr/share/doc/parrot/LICENSE"
    expected = hashlib.sha256((Path(__file__).resolve().parents[1] / "LICENSE").read_bytes()).hexdigest()
    result = docker("run", "--rm", "--pull=never", "--network", "none", "--read-only",
                    "--entrypoint", "sha256sum", image_id, path)
    if result.stdout.strip() != f"{expected}  {path}":
        raise RuntimeError(f"{image_id} contains an incorrect {path}: {result.stdout.strip()!r}")
