#!/usr/bin/env python3
"""Partition the actual Cargo test targets without omitting new targets (ADR 0269, ADR 0264)."""

import argparse
from collections import deque
import functools
import json
import os
from pathlib import Path
import re
import subprocess
import tomllib

ROOT = Path(__file__).resolve().parents[1]
PARTITIONS = (
    "foundation", "server-unit", "identity", "execution", "persistence",
    "collaboration", "federation", "knowledge-marketplace",
)
SERVER_PARTITIONS = tuple(p for p in PARTITIONS if p != "foundation")
# Shards per partition, two unless listed here. The `collaboration` scenarios mostly wait for
# workers: two shards took over 97 minutes each, while no other shard took more than 33 (ADR 0280).
# `.github/workflows/rust-partition.yml` lists the same numbers, and its unit test compares them.
SHARD_COUNTS = {"collaboration": 6}
PERSISTENCE = {
    "migrations", "postgres", "reinhardt_persistence", "record_constraints",
    "composite_keys", "startup", "providers", "provider_timeout_persistence",
    "orchestration", "observation",
}

APP_TO_PARTITION = {
    "identity": "identity",
    "registry": "collaboration",
    "workspaces": "collaboration",
    "collections": "collaboration",
    "drives": "collaboration",
    "uploads": "collaboration",
    "federation": "federation",
    "knowledge": "knowledge-marketplace",
    "marketplace": "knowledge-marketplace",
    "operations": "execution",
    "execution": "execution",
}

# Consolidated partition binaries under `server/tests/` plus the four
# process-isolated binaries that mutate process-global state (ADR 0269).
CONSOLIDATED_SERVER_TESTS = {
    "identity": "identity",
    "execution": "execution",
    "persistence": "persistence",
    "collaboration": "collaboration",
    "federation": "federation",
    "knowledge_marketplace": "knowledge-marketplace",
}
ISOLATED_SERVER_TESTS = {
    "authority_changes": "identity",
    "provider_credentials": "identity",
    "execution_pods": "execution",
    "page_reading": "execution",
}
EXPLICIT_SERVER_TESTS = {**CONSOLIDATED_SERVER_TESTS, **ISOLATED_SERVER_TESTS}

# Non-test support crates that depend on `aidash-server` and must stay out of
# `foundation` builds so `foundation` never compiles `aidash-server`.
FOUNDATION_EXCLUDED_PACKAGES = ("aidash-server", "aidash-server-test-support")

_CONSOLIDATED_MOD_RE = re.compile(
    r'#\[\s*path\s*=\s*"([^"]+)"\s*\]\s*(?:#\[[^\]]*\]\s*)*mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;'
)
_DIRECT_PATH_RE = re.compile(
    r'(?:#\[\s*path\s*=\s*"([^"]+)"\s*\]|\binclude(?:_str|_bytes)?!\s*\(\s*"([^"]+)"\s*\))'
)
_MANIFEST_CONCAT_RE = re.compile(
    r'\binclude(?:_str|_bytes)?!\s*\(\s*concat!\s*\(\s*env!\s*\(\s*"CARGO_MANIFEST_DIR"\s*\)\s*,\s*"([^"]+)"\s*\)\s*\)'
)


def shards(partition):
    """The shard numbers of a partition, starting at 1."""
    return range(1, SHARD_COUNTS.get(partition, 2) + 1)


def server_test_partition(source, target):
    app = source.parts[0]
    if app == "execution" and target in PERSISTENCE:
        return "persistence"
    return APP_TO_PARTITION[app]


def manifest_test_partitions(root=ROOT):
    """Resolve declared server targets and consolidated modules without invoking Cargo.

    Maps both the declared `[[test]]` path and, for consolidated `server/tests/*.rs`
    binaries, every included `server/src/apps/**` module file to its owning partition
    so path-scoped CI (`ci_scope.py`, ADR 0264) works seamlessly with ADR 0269.
    """
    resolved_root = Path(root).resolve()
    with (resolved_root / "server/Cargo.toml").open("rb") as manifest:
        server = tomllib.load(manifest)
    if server.get("package", {}).get("autotests") is not False:
        raise ValueError("Server has implicit test targets; cannot scope from its manifest")
    targets: dict[str, set[str]] = {}
    for target in server.get("test", ()):
        name = target["name"]
        rel_path = Path("server") / target["path"]
        abs_path = (resolved_root / rel_path).resolve()
        if not abs_path.is_file():
            raise ValueError(f"Declared server test target does not exist: {rel_path}")
        if name in CONSOLIDATED_SERVER_TESTS:
            partition = CONSOLIDATED_SERVER_TESTS[name]
            targets.setdefault(rel_path.as_posix(), set()).add(partition)
            matches = list(_CONSOLIDATED_MOD_RE.finditer(abs_path.read_text(encoding="utf-8")))
            if not matches:
                raise ValueError(f"Consolidated server test {rel_path} declares no #[path] modules")
            for match in matches:
                mod_rel_raw, mod_name = match.group(1), match.group(2)
                mod_abs = (abs_path.parent / mod_rel_raw).resolve()
                if not mod_abs.is_file():
                    raise ValueError(f"Consolidated module {mod_rel_raw} in {rel_path} is missing")
                mod_rel = mod_abs.relative_to(resolved_root)
                # Verify every consolidated module lives under server/src/apps/<known-app>/
                # and matches the partition rule for its app and module name.
                app_source = mod_rel.relative_to("server/src/apps")
                if app_source.parts[0] not in APP_TO_PARTITION:
                    raise ValueError(f"Unknown server app in consolidated module: {mod_rel}")
                expected_partition = server_test_partition(app_source, mod_name)
                if expected_partition != partition:
                    raise ValueError(
                        f"Consolidated module {mod_rel} ({mod_name}) belongs in {expected_partition}, not {partition}"
                    )
                targets.setdefault(mod_rel.as_posix(), set()).add(partition)
        else:
            source = rel_path.relative_to("server/src/apps")
            partition = server_test_partition(source, name)
            if name in ISOLATED_SERVER_TESTS and ISOLATED_SERVER_TESTS[name] != partition:
                raise ValueError(
                    f"Isolated target {name} partition mismatch: {ISOLATED_SERVER_TESTS[name]} != {partition}"
                )
            targets.setdefault(rel_path.as_posix(), set()).add(partition)
    if not targets:
        raise ValueError("No explicit server test targets")
    return targets


@functools.lru_cache(maxsize=8)
def _reverse_server_app_consumers(resolved_root_str: str) -> dict[str, frozenset[str]]:
    """Map repo-relative referenced files to `server/src/apps/**/*.rs` consumers."""
    root = Path(resolved_root_str)
    apps_dir = root / "server" / "src" / "apps"
    if not apps_dir.is_dir():
        raise ValueError(f"Missing server apps directory: {apps_dir}")

    reverse: dict[str, set[str]] = {}
    root_prefix = resolved_root_str.rstrip(os.sep) + os.sep
    server_dir = os.path.join(resolved_root_str, "server")

    def record(raw_candidate: str, consumer_rel: str) -> None:
        norm = os.path.normpath(raw_candidate)
        if not norm.startswith(root_prefix):
            return
        rel = norm[len(root_prefix):].replace(os.sep, "/")
        if rel and rel != consumer_rel:
            reverse.setdefault(rel, set()).add(consumer_rel)

    for rs_file in sorted(apps_dir.rglob("*.rs")):
        text = rs_file.read_text(encoding="utf-8")
        if "path" not in text and "include" not in text:
            continue
        consumer_rel = rs_file.relative_to(root).as_posix()
        parent_str = str(rs_file.parent)
        mod_dir = rs_file.with_suffix("")
        mod_dir_str = str(mod_dir) if mod_dir.is_dir() else None

        for match in _DIRECT_PATH_RE.finditer(text):
            rel_target = match.group(1) or match.group(2)
            record(os.path.join(parent_str, rel_target), consumer_rel)
            if mod_dir_str is not None:
                record(os.path.join(mod_dir_str, rel_target), consumer_rel)

        for match in _MANIFEST_CONCAT_RE.finditer(text):
            rel_target = match.group(1).lstrip("/")
            record(os.path.join(server_dir, rel_target), consumer_rel)

    return {key: frozenset(values) for key, values in reverse.items()}


def transitive_server_app_consumers(rel_path: str, root=ROOT) -> set[str]:
    """Return all transitive `server/src/apps/**/*.rs` files referencing `rel_path`."""
    reverse = _reverse_server_app_consumers(str(Path(root).resolve()))
    seen: set[str] = set()
    queue = deque(reverse.get(rel_path, ()))
    while queue:
        current = queue.popleft()
        if current in seen:
            continue
        seen.add(current)
        for parent in reverse.get(current, ()):
            if parent not in seen:
                queue.append(parent)
    return seen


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
                # test harnesses for them (ADR 0269). Application binaries needed
                # via CARGO_BIN_EXE_* are still built by Cargo for integration tests.
                continue
            elif target["kind"] == ["test"]:
                name = target["name"]
                if name in EXPLICIT_SERVER_TESTS:
                    partition = EXPLICIT_SERVER_TESTS[name]
                else:
                    source = Path(target["src_path"]).relative_to(Path(root) / "server/src/apps")
                    partition = server_test_partition(source, name)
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
    parser.add_argument("--shard-count", action="store_true", help="print how many shards --partition has")
    parser.add_argument("--coverage", action="store_true")
    parser.add_argument("--server-all", action="store_true")
    args = parser.parse_args()
    if args.shard_count:
        if args.partition is None:
            parser.error("--shard-count needs --partition")
        print(len(shards(args.partition)))
        return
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
