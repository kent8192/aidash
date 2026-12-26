#!/usr/bin/env python3
"""Share Cargo's test executables (instrumented or plain) between fresh CI runners."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile

ROOT = Path.cwd().resolve()
TARGET = Path(os.environ["CARGO_TARGET_DIR"]).resolve()
RUNNER = Path(__file__).with_name("rust-test-shard.py").resolve()


def build(archive, arguments, *, clean_test_binaries=False):
    # Cargo also emits the application binaries referenced by CARGO_BIN_EXE_*.
    output = subprocess.check_output([
        "cargo", "test", "--locked", "--no-run", "--message-format=json-render-diagnostics",
        *arguments,
    ], text=True)
    executables = set()
    test_executables = set()
    tests = []
    for line in output.splitlines():
        item = json.loads(line)
        if item["reason"] != "compiler-artifact" or not item["executable"]:
            continue
        binary = Path(item["executable"]).relative_to(TARGET)
        executables.add(binary)
        if item["profile"]["test"]:
            test_executables.add(binary)
            directory = Path(item["manifest_path"]).parent.relative_to(ROOT)
            tests.append([str(directory), str(binary)])
    if not tests:
        raise SystemExit("Cargo produced no test executables")
    manifest = TARGET / "tests.json"
    manifest.write_text(json.dumps(dict(root=str(ROOT), target=str(TARGET), tests=tests)))
    with tarfile.open(archive, "w:gz", compresslevel=1) as bundle:
        for path in sorted(executables | {Path("tests.json")}):
            bundle.add(TARGET / path, arcname=str(path))
    manifest.unlink(missing_ok=True)
    if clean_test_binaries:
        # Remove only this partition's linked test executables so shared .rlib/.rmeta
        # artifacts and CARGO_BIN_EXE_* binaries remain cached for the next partition.
        for binary in sorted(test_executables):
            (TARGET / binary).unlink(missing_ok=True)


def run(archive):
    # Each shard owns a clean target so no profiles leak into its LCOV output.
    TARGET.mkdir(parents=True, exist_ok=True)
    if any(TARGET.iterdir()):
        raise SystemExit("Shared test execution requires an empty target directory")
    with tarfile.open(archive, "r:gz") as bundle:
        bundle.extractall(TARGET, filter="data")
    manifest = json.loads((TARGET / "tests.json").read_text())
    if manifest["root"] != str(ROOT) or manifest["target"] != str(TARGET):
        raise SystemExit("Cargo embeds absolute paths. Restore at the original workspace path.")
    for directory, binary in manifest["tests"]:
        subprocess.run([sys.executable, RUNNER, TARGET / binary], cwd=ROOT / directory, check=True)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    build_cmd = sub.add_parser("build")
    build_cmd.add_argument("--clean-test-binaries", action="store_true")
    build_cmd.add_argument("archive")
    build_cmd.add_argument("arguments", nargs=argparse.REMAINDER)
    run_cmd = sub.add_parser("run")
    run_cmd.add_argument("archive")
    args = parser.parse_args(argv)
    if args.command == "build":
        cargo_args = args.arguments[1:] if args.arguments and args.arguments[0] == "--" else args.arguments
        build(args.archive, cargo_args, clean_test_binaries=args.clean_test_binaries)
    else:
        run(args.archive)


if __name__ == "__main__":
    main()
