"""Command-line metadata is optional; process birth identity remains mandatory."""
from pathlib import Path
import sys


def command_line(process):
    try:
        return process.cmdline()
    except OSError as error:
        # macOS sysctl can fail with errno 0 while a process is exiting. Do not
        # discard its already sampled PID/create_time or suppress other errors.
        if sys.platform == 'darwin' and error.errno == 0 and 'sysctl(KERN_PROCARGS2)' in str(error):
            return ['<command unavailable: macOS process-exit sysctl race>']
        raise


def record_raylet(row, executable, expected):
    """Retain a positive executable observation for this PID and creation time."""
    if executable and Path(executable).resolve() == expected:
        row['raylet_executable'] = executable
