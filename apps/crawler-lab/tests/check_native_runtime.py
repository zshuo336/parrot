# SPDX-License-Identifier: AGPL-3.0-only
"""Open a staged crawler component from a process started outside Cargo."""
import ctypes
from pathlib import Path
import shutil
import sys
import tempfile

with tempfile.TemporaryDirectory() as directory:
    source = Path(sys.argv[1])
    staged = Path(directory) / source.name
    shutil.copyfile(source, staged)
    library = ctypes.CDLL(str(staged))
    if ctypes.c_uint32.in_dll(library, 'PARROT_ABI_META').value != 1:
        raise RuntimeError('expected a loaded Parrot ABI v1 component')
