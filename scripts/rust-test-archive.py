#!/usr/bin/env python3
"""Build, pack, extract, and execute Rust test archives (instrumented or plain; ADR 0269, ADR 0264)."""

import argparse
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile

ROOT = Path.cwd().resolve()
TARGET = Path(os.environ["CARGO_TARGET_DIR"]).resolve()
RUNNER = Path(__file__).with_name("rust-test-shard.py").resolve()


def load_partitions_module():
    spec = importlib.util.spec_from_file_location(
        "rust_test_partitions", Path(__file__).with_name("rust-test-partitions.py"),
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def collect_cargo_executables(command):
    output = subprocess.check_output(command, text=True)
    helper_bins = set()
    test_items = []
    for line in output.splitlines():
        if not line.startswith("{"):
            continue
        item = json.loads(line)
        if item.get("reason") != "compiler-artifact" or not item.get("executable"):
            continue
        binary = Path(item["executable"]).relative_to(TARGET)
        target = item["target"]
        if item["profile"]["test"]:
            directory = Path(item["manifest_path"]).parent.relative_to(ROOT)
            test_items.append({
                "package": item["package_id"],
                "target": target["name"],
                "kind": target["kind"][0],
                "directory": str(directory),
                "binary": str(binary),
            })
        else:
            helper_bins.add(str(binary))
    return sorted(helper_bins), test_items


def write_archive(archive, helper_bins, tests, test_env_bin=None, *, clean_test_binaries=False):
    executables = {Path(b) for b in helper_bins}
    test_executables = {Path(binary) for _, binary in tests}
    executables.update(test_executables)
    if test_env_bin:
        executables.add(Path(test_env_bin))
    manifest_data = dict(
        root=str(ROOT),
        target=str(TARGET),
        tests=tests,
        test_env_bin=test_env_bin,
    )
    manifest = TARGET / "tests.json"
    manifest.write_text(json.dumps(manifest_data))
    with tarfile.open(archive, "w:gz", compresslevel=1) as bundle:
        for path in sorted(executables | {Path("tests.json")}):
            bundle.add(TARGET / path, arcname=str(path))
    manifest.unlink(missing_ok=True)
    if clean_test_binaries:
        # Remove only this partition's linked test executables so shared .rlib/.rmeta
        # artifacts, CARGO_BIN_EXE_* binaries, and aidash-test-env remain cached.
        for binary in sorted(test_executables):
            (TARGET / binary).unlink(missing_ok=True)


def build_test_env_if_present():
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=ROOT,
    ))
    names = {p["name"] for p in metadata["packages"]}
    if "aidash-test-infra" not in names:
        return None
    bins, _ = collect_cargo_executables([
        "cargo", "build", "--locked", "-p", "aidash-test-infra", "--bin", "aidash-test-env",
        "--message-format=json-render-diagnostics",
    ])
    for binary in bins:
        if Path(binary).name == "aidash-test-env":
            return binary
    return None


def _is_foundation_only_args(arguments):
    for idx, arg in enumerate(arguments[:-1]):
        if arg == "--exclude" and arguments[idx + 1] == "aidash-server":
            return True
    return False


def build(archive, arguments, *, clean_test_binaries=False):
    """Build one partition's test executables (instrumented or plain) into an archive."""
    helper_bins, test_items = collect_cargo_executables([
        "cargo", "test", "--locked", "--no-run", "--message-format=json-render-diagnostics",
        *arguments,
    ])
    tests = [[item["directory"], item["binary"]] for item in test_items]
    if not tests:
        raise SystemExit("Cargo produced no test executables")
    test_env_bin = None if _is_foundation_only_args(arguments) else build_test_env_if_present()
    write_archive(
        archive,
        helper_bins,
        tests,
        test_env_bin=test_env_bin,
        clean_test_binaries=clean_test_binaries,
    )


def build_server_shared(index_path):
    """Build aidash_server once for all seven server partitions and write an index."""
    partitions_mod = load_partitions_module()
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=ROOT,
    ))
    inv = partitions_mod.inventory(metadata, ROOT)
    build_args = partitions_mod.server_all_build_arguments(metadata, inv)
    helper_bins, test_items = collect_cargo_executables([
        "cargo", "test", "--locked", "--no-run", "--message-format=json-render-diagnostics",
        *build_args,
    ])
    # Cargo already builds the application binaries referenced via CARGO_BIN_EXE_*
    # alongside integration tests. A second cargo build would use the dev profile
    # instead of test and recompile the server's dependency graph.
    required_bins = {
        target["name"]
        for package in metadata["packages"] if package["name"] == "aidash-server"
        for target in package["targets"] if target["kind"] == ["bin"]
    }
    present_bins = {
        Path(binary).name.removesuffix(".exe")
        for binary in helper_bins if (TARGET / binary).is_file()
    }
    if missing := required_bins - present_bins:
        raise SystemExit(f"Shared server build did not produce required application binaries: {sorted(missing)}")
    test_env_bin = build_test_env_if_present()

    by_target = {}
    for item in test_items:
        by_target[(item["kind"], item["target"].replace("-", "_"))] = [
            item["directory"],
            item["binary"],
        ]

    partition_tests = {}
    for partition in partitions_mod.SERVER_PARTITIONS:
        selected = []
        for entry in sorted(inv[partition], key=lambda x: (x["kind"], x["target"])):
            key = (entry["kind"], entry["target"].replace("-", "_"))
            if key not in by_target:
                raise SystemExit(f"Shared server build did not produce test target {key}")
            selected.append(by_target[key])
        partition_tests[partition] = selected

    Path(index_path).write_text(json.dumps({
        "root": str(ROOT),
        "target": str(TARGET),
        "helper_bins": helper_bins,
        "test_env_bin": test_env_bin,
        "partitions": partition_tests,
    }, indent=2))


def pack_partition(index_path, partition, archive):
    """Package one server partition from a prior `build-server-shared` index."""
    index = json.loads(Path(index_path).read_text())
    tests = index["partitions"].get(partition)
    if not tests:
        raise SystemExit(f"No tests recorded for partition {partition}")
    helpers = [] if partition == "server-unit" else index["helper_bins"]
    write_archive(archive, helpers, tests, test_env_bin=index.get("test_env_bin"))


def extract(archive):
    """Extract an archive into an empty target directory."""
    TARGET.mkdir(parents=True, exist_ok=True)
    if any(TARGET.iterdir()):
        raise SystemExit("Shared test execution requires an empty target directory")
    with tarfile.open(archive, "r:gz") as bundle:
        bundle.extractall(TARGET, filter="data")
    manifest = json.loads((TARGET / "tests.json").read_text())
    if manifest["root"] != str(ROOT) or manifest["target"] != str(TARGET):
        raise SystemExit("Cargo embeds absolute paths. Restore at the original workspace path.")
    return manifest


def run_extracted():
    manifest = json.loads((TARGET / "tests.json").read_text())
    if manifest["root"] != str(ROOT) or manifest["target"] != str(TARGET):
        raise SystemExit("Cargo embeds absolute paths. Restore at the original workspace path.")
    # Run every binary: stopping at the first failure hides what the others found.
    failed = [
        binary
        for directory, binary in manifest["tests"]
        if subprocess.run([sys.executable, RUNNER, TARGET / binary], cwd=ROOT / directory).returncode
    ]
    if failed:
        raise SystemExit("Failed test binaries: " + ", ".join(failed))


def run(archive):
    extract(archive)
    run_extracted()


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    build_cmd = sub.add_parser("build")
    build_cmd.add_argument("--clean-test-binaries", action="store_true")
    build_cmd.add_argument("archive")
    build_cmd.add_argument("arguments", nargs=argparse.REMAINDER)

    shared_cmd = sub.add_parser("build-server-shared")
    shared_cmd.add_argument("index_path")

    pack_cmd = sub.add_parser("pack-partition")
    pack_cmd.add_argument("index_path")
    pack_cmd.add_argument("partition")
    pack_cmd.add_argument("archive")

    extract_cmd = sub.add_parser("extract")
    extract_cmd.add_argument("archive")

    sub.add_parser("run-extracted")

    run_cmd = sub.add_parser("run")
    run_cmd.add_argument("archive")

    args = parser.parse_args(argv)
    if args.command == "build":
        cargo_args = args.arguments[1:] if args.arguments and args.arguments[0] == "--" else args.arguments
        build(args.archive, cargo_args, clean_test_binaries=args.clean_test_binaries)
    elif args.command == "build-server-shared":
        build_server_shared(args.index_path)
    elif args.command == "pack-partition":
        pack_partition(args.index_path, args.partition, args.archive)
    elif args.command == "extract":
        extract(args.archive)
    elif args.command == "run-extracted":
        run_extracted()
    elif args.command == "run":
        run(args.archive)


if __name__ == "__main__":
    main()
