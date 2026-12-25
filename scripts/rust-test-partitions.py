#!/usr/bin/env python3
"""Partition the actual Cargo test targets without omitting new targets (ADR 0263)."""

import argparse
import json
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[1]
PARTITIONS = (
    "foundation", "server-unit", "identity", "execution", "persistence",
    "collaboration", "federation", "knowledge-marketplace",
)
SERVER_PARTITIONS = tuple(p for p in PARTITIONS if p != "foundation")
SHARDS = (1, 2)
PERSISTENCE = {
    "migrations", "postgres", "reinhardt_persistence", "record_constraints",
    "composite_keys", "startup", "providers", "provider_timeout_persistence",
    "orchestration", "observation",
}

# Consolidated partition binaries under `server/tests/` plus the four
# process-isolated binaries that mutate process-global state (ADR 0263).
EXPLICIT_SERVER_TESTS = {
    "identity": "identity",
    "authority_changes": "identity",
    "provider_credentials": "identity",
    "execution": "execution",
    "execution_pods": "execution",
    "page_reading": "execution",
    "persistence": "persistence",
    "collaboration": "collaboration",
    "federation": "federation",
    "knowledge_marketplace": "knowledge-marketplace",
}

# Non-test support crates that depend on `aidash-server` and must stay out of
# `foundation` builds so `build-foundation` never compiles `aidash-server`.
FOUNDATION_EXCLUDED_PACKAGES = ("aidash-server", "aidash-server-test-support")


def inventory(metadata, root=ROOT):
    partitions = {name: [] for name in PARTITIONS}
    members = set(metadata["workspace_members"])
    for package in metadata["packages"]:
        if package["id"] not in members:
            continue
        for target in package["targets"]:
            if not target["test"]:
                continue
            if package["name"] != "aidash-server":
                partition = "foundation"
            elif target["kind"] == ["lib"]:
                partition = "server-unit"
            elif target["kind"] == ["bin"]:
                # Server binaries carry zero unit tests; skip compiling extra
                # test harnesses for them (ADR 0263). Application binaries needed
                # via CARGO_BIN_EXE_* are still built by Cargo for integration tests.
                continue
            elif target["kind"] == ["test"]:
                name = target["name"]
                if name in EXPLICIT_SERVER_TESTS:
                    partition = EXPLICIT_SERVER_TESTS[name]
                else:
                    source = Path(target["src_path"]).relative_to(root / "server/src/apps")
                    app = source.parts[0]
                    partition = {
                        "identity": "identity", "registry": "collaboration",
                        "workspaces": "collaboration", "federation": "federation",
                        "knowledge": "knowledge-marketplace",
                        "marketplace": "knowledge-marketplace",
                        "operations": "execution", "execution": "execution",
                    }[app]
                    if app == "execution" and name in PERSISTENCE:
                        partition = "persistence"
            else:
                raise ValueError(f"Unpartitioned target kind: {target['name']} {target['kind']}")
            partitions[partition].append({
                "package": package["name"], "target": target["name"],
                "kind": target["kind"][0],
            })
    identities = [(item["package"], item["kind"], item["target"])
                  for items in partitions.values() for item in items]
    if len(identities) != len(set(identities)) or any(not items for items in partitions.values()):
        raise ValueError("Test partitions must be nonempty and contain every target once")
    return partitions


def command_arguments(metadata, partitions, partition, coverage=False):
    selected = {item["package"] for item in partitions[partition]}
    members = set(metadata["workspace_members"])
    workspace_names = sorted(
        package["name"] for package in metadata["packages"] if package["id"] in members
    )
    if partition == "foundation":
        # Never compile `aidash-server` or `aidash-server-test-support` in `foundation`.
        arguments = ["--workspace"]
        for excluded in FOUNDATION_EXCLUDED_PACKAGES:
            if excluded in workspace_names:
                arguments += ["--exclude", excluded]
        return [*arguments, "--all-targets"]

    if coverage:
        # Instrument every workspace crate, including libraries called by server tests.
        # Only test execution is restricted; --exclude would also erase its coverage.
        arguments = ["--workspace"]
        for name in workspace_names:
            if name not in selected:
                arguments += ["--exclude-from-test", name]
    else:
        arguments = ["-p", "aidash-server"]

    if partition == "server-unit":
        return [*arguments, "--lib"]
    for item in sorted(partitions[partition], key=lambda item: item["target"]):
        arguments += ["--test", item["target"]]
    return arguments


def server_all_build_arguments(metadata, partitions):
    """Cargo arguments that compile every server test partition in one invocation."""
    arguments = ["-p", "aidash-server", "--lib"]
    for partition in SERVER_PARTITIONS:
        if partition == "server-unit":
            continue
        for item in sorted(partitions[partition], key=lambda item: item["target"]):
            arguments += ["--test", item["target"]]
    return arguments


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--partition", choices=PARTITIONS)
    parser.add_argument("--check", action="store_true")
    parser.add_argument("--coverage", action="store_true")
    parser.add_argument("--server-all", action="store_true")
    args = parser.parse_args()
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=ROOT,
    ))
    partitions = inventory(metadata)
    if args.server_all:
        print("\n".join(server_all_build_arguments(metadata, partitions)))
    elif args.check or args.partition is None:
        print(json.dumps(partitions, indent=2))
    else:
        print("\n".join(command_arguments(metadata, partitions, args.partition, args.coverage)))


if __name__ == "__main__":
    main()
