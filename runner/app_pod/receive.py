#!/usr/bin/env python3
"""Takes an app package into an App Pod (#1658 d48, d49).

`wait DIR` runs as the Pod's init container until `DIR/files` exists.
`receive DIR DIGEST` reads the package, a tar archive, from stdin. It checks the
SHA-256 digest and publishes the files in one step, so the app starts with all of
them or not at all. Receiving the same package again changes nothing.
"""

from __future__ import annotations

import hashlib
import io
import os
import pathlib
import shutil
import sys
import tarfile
import tempfile
import time

MAX_PACKAGE_BYTES = 64 * 1024 * 1024


class Refused(Exception):
    """The archive is not the package this Pod waits for."""


def wait(root: pathlib.Path, poll: float = 0.05) -> None:
    while not (root / "files").is_dir():
        time.sleep(poll)


def receive(root: pathlib.Path, digest: str, archive: bytes) -> None:
    if len(archive) > MAX_PACKAGE_BYTES:
        raise Refused("the package is larger than 64 MiB")
    if hashlib.sha256(archive).hexdigest() != digest:
        raise Refused("the package does not have the expected digest")
    target = root / "files"
    if target.is_dir():
        return
    staging = pathlib.Path(tempfile.mkdtemp(prefix=".new-", dir=root))
    try:
        with tarfile.open(fileobj=io.BytesIO(archive), mode="r:") as package:
            total = 0
            for member in package:
                path = pathlib.PurePosixPath(member.name)
                if not member.isfile() or path.is_absolute() or ".." in path.parts:
                    raise Refused(f"the package holds an unsafe entry: {member.name!r}")
                total += member.size
                if total > MAX_PACKAGE_BYTES:
                    raise Refused("the package is larger than 64 MiB")
                source = package.extractfile(member)
                assert source is not None
                file = staging / path
                file.parent.mkdir(parents=True, exist_ok=True)
                with file.open("xb") as out:
                    shutil.copyfileobj(source, out)
        staging.chmod(0o755)
        try:
            os.rename(staging, target)
        except OSError:
            # Another copy of the same package came first.
            if not target.is_dir():
                raise
    finally:
        shutil.rmtree(staging, ignore_errors=True)


def main(argv: list[str]) -> int:
    match argv:
        case ["wait", root]:
            wait(pathlib.Path(root))
        case ["receive", root, digest]:
            archive = sys.stdin.buffer.read(MAX_PACKAGE_BYTES + 1)
            try:
                receive(pathlib.Path(root), digest, archive)
            except (Refused, tarfile.TarError) as error:
                print(error, file=sys.stderr)
                return 1
        case _:
            print("usage: receive.py wait DIR | receive DIR DIGEST", file=sys.stderr)
            return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
