"""Embedded in the test binary so archived tests do not need a source checkout."""

import os
import subprocess
import sys
import time
from uuid import UUID


def docker(*args):
    return subprocess.run(
        ["docker", *args], check=True, timeout=10, stdout=subprocess.PIPE, text=True
    ).stdout.split()


def reap(label, abrupt):
    # The owner can die while Docker is still processing a create request.
    # Rescan after a grace period in that case, even if the first list was empty.
    for delay in (0, 1, 2, 4, 8, 16):
        time.sleep(delay)
        try:
            ids = docker("ps", "-aq", "--no-trunc", "--filter", f"label={label}")
            if ids:
                docker("rm", "-fv", *ids)
            if not abrupt or delay >= 8:
                return
        except (OSError, subprocess.SubprocessError) as error:
            print(
                f"Test container cleanup for {label} failed: {error}", file=sys.stderr
            )
    sys.exit(f"Could not clean up test containers with {label}")


def main(label):
    # Only a concrete owner UUID can select containers. A bare label would
    # also match unrelated concurrent runs.
    key, _, value = label.partition("=")
    if key != "org.aidash.test-owner" or str(UUID(value)) != value:
        sys.exit("Invalid test container owner")
    sys.stdout.write("+")
    sys.stdout.flush()
    message = sys.stdin.readline()
    if message == "transfer\n":
        return
    if message.startswith("runner "):
        pid = int(message.split()[1])
        while True:
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                break
            time.sleep(1)
    reap(label, abrupt=not message)


if __name__ == "__main__":
    main(sys.argv[1])
