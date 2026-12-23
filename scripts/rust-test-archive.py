#!/usr/bin/env python3
"""Share Cargo's instrumented test executables between two fresh CI runners."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile

ROOT = Path.cwd().resolve()
TARGET = Path(os.environ["CARGO_TARGET_DIR"]).resolve()
RUNNER = Path(__file__).with_name("rust-test-shard.py").resolve()


def build(archive, arguments):
    # Cargo also emits the application binaries referenced by CARGO_BIN_EXE_*.
    output = subprocess.check_output([
        "cargo", "test", "--locked", "--no-run", "--message-format=json-render-diagnostics",
        *arguments,
    ], text=True)
    executables = set()
    tests = []
    for line in output.splitlines():
        item = json.loads(line)
        if item["reason"] != "compiler-artifact" or not item["executable"]:
            continue
        binary = Path(item["executable"]).relative_to(TARGET)
        executables.add(binary)
        if item["profile"]["test"]:
            directory = Path(item["manifest_path"]).parent.relative_to(ROOT)
            tests.append([str(directory), str(binary)])
    if not tests:
        raise SystemExit("Cargo produced no test executables")
    manifest = TARGET / "tests.json"
    manifest.write_text(json.dumps(dict(root=str(ROOT), target=str(TARGET), tests=tests)))
    with tarfile.open(archive, "w:gz", compresslevel=1) as bundle:
        for path in sorted(executables | {Path("tests.json")}):
            bundle.add(TARGET / path, arcname=str(path))


def run(archive):
    # Each shard owns a clean target so no profiles leak into its LCOV output.
    TARGET.mkdir(parents=True, exist_ok=True)
    if any(TARGET.iterdir()):
        raise SystemExit("Shared test execution requires an empty coverage target")
    with tarfile.open(archive, "r:gz") as bundle:
        bundle.extractall(TARGET, filter="data")
    manifest = json.loads((TARGET / "tests.json").read_text())
    if manifest["root"] != str(ROOT) or manifest["target"] != str(TARGET):
        raise SystemExit("Cargo embeds absolute paths. Restore at the original workspace path.")
    for directory, binary in manifest["tests"]:
        subprocess.run([sys.executable, RUNNER, TARGET / binary], cwd=ROOT / directory, check=True)


if __name__ == "__main__":
    if sys.argv[1] == "build":
        build(sys.argv[2], sys.argv[3:])
    elif sys.argv[1] == "run":
        run(sys.argv[2])
    else:
        raise SystemExit("Expected build or run")
