"""ADR 0271. Executed exclusively inside the disposable Runner sandbox."""
import json
import os
import subprocess
import sys
from pathlib import Path

source, root = map(Path, sys.argv[1:])
with source.open("rb") as bundle:
    command = json.loads(bundle.readline())
    if not isinstance(command, str) or not command.strip() or len(command) > 2000:
        raise ValueError("invalid Fold command")
    for header in bundle:
        name, size = json.loads(header)
        if any(part in ("", ".", "..") for part in name.split("/")) or size < 0:
            raise ValueError("invalid Fold file")
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("xb") as output:
            while size:
                block = bundle.read(min(size, 65536))
                if not block:
                    raise ValueError("incomplete Fold file")
                output.write(block)
                size -= len(block)

# No Agent environment, Egress credentials, or persistent writable mounts.
# Drain both streams even when the command exceeds the diagnostic limit.
with subprocess.Popen(
    ["/bin/sh", "-c", command],
    cwd=root,
    env={"PATH": os.defpath + ":/usr/local/bin", "HOME": "/tmp", "LANG": "C.UTF-8"},
    stdin=subprocess.DEVNULL,
    stdout=subprocess.PIPE,
    stderr=subprocess.STDOUT,
) as process:
    tail = b""
    for chunk in iter(lambda: process.stdout.read(65536), b""):
        tail = (tail + chunk)[-4096:]
    print(json.dumps({"exit_code": process.wait(), "output": tail.decode(errors="replace")}))
