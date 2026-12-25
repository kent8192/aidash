#!/usr/bin/env python3
"""Build, pack, extract, and execute instrumented Rust test archives (ADR 0263)."""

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


def write_archive(archive, helper_bins, tests, test_env_bin=None):
    executables = {Path(b) for b in helper_bins}
    executables.update(Path(binary) for _, binary in tests)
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


def build(archive, arguments):
    """Build one partition's instrumented test executables into an archive."""
    helper_bins, test_items = collect_cargo_executables([
        "cargo", "test", "--locked", "--no-run", "--message-format=json-render-diagnostics",
        *arguments,
    ])
    tests = [[item["directory"], item["binary"]] for item in test_items]
    if not tests:
        raise SystemExit("Cargo produced no test executables")
    # Also bundle aidash-test-env if the workspace defines aidash-test-infra.
    test_env_bin = build_test_env_if_present()
    write_archive(archive, helper_bins, tests, test_env_bin=test_env_bin)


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
    """Extract an archive into an empty coverage target directory."""
    TARGET.mkdir(parents=True, exist_ok=True)
    if any(TARGET.iterdir()):
        raise SystemExit("Shared test execution requires an empty coverage target")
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
    for directory, binary in manifest["tests"]:
        subprocess.run([sys.executable, RUNNER, TARGET / binary], cwd=ROOT / directory, check=True)


def run(archive):
    extract(archive)
    run_extracted()


if __name__ == "__main__":
    action = sys.argv[1]
    if action == "build":
        build(sys.argv[2], sys.argv[3:])
    elif action == "build-server-shared":
        build_server_shared(sys.argv[2])
    elif action == "pack-partition":
        pack_partition(sys.argv[2], sys.argv[3], sys.argv[4])
    elif action == "extract":
        extract(sys.argv[2])
    elif action == "run-extracted":
        run_extracted()
    elif action == "run":
        run(sys.argv[2])
    else:
        raise SystemExit(f"Unexpected action: {action}")
