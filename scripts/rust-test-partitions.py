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
PARTITIONS = ("foundation", "server-unit", "execution")
SERVER_PARTITIONS = tuple(p for p in PARTITIONS if p != "foundation")
# Shards per partition, two unless listed here (ADR 0280). When a partition needs another count,
# `.github/workflows/rust-partition.yml` must list the same numbers; its unit test compares them.
SHARD_COUNTS: dict[str, int] = {}

APP_TO_PARTITION = {
    "workspaces": "execution",
    "identity": "execution",
    "registry": "execution",
    "execution": "execution",
    "knowledge": "execution",
    "runner": "execution",
}

CONSOLIDATED_SERVER_TESTS = {
    "workspace": "execution",
    "execution": "execution",
}
ISOLATED_SERVER_TESTS: dict[str, str] = {}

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
    if source.parent == Path("tests"):
        return CONSOLIDATED_SERVER_TESTS.get(target, "execution")
    if source.parts[:2] == ("src", "apps") and len(source.parts) >= 3:
        app = source.parts[2].removesuffix(".rs")
        if app in APP_TO_PARTITION:
            return APP_TO_PARTITION[app]
    return "execution"


def manifest_test_partitions(root=ROOT):
    """Resolve declared server targets and consolidated modules without invoking Cargo."""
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
        partition = server_test_partition(Path(target["path"]), name)
        targets.setdefault(rel_path.as_posix(), set()).add(partition)
        if rel_path.parent == Path("server/tests"):
            matches = list(_CONSOLIDATED_MOD_RE.finditer(abs_path.read_text(encoding="utf-8")))
            for match in matches:
                mod_rel_raw, mod_name = match.group(1), match.group(2)
                mod_abs = (abs_path.parent / mod_rel_raw).resolve()
                if not mod_abs.is_file():
                    raise ValueError(f"Consolidated module {mod_rel_raw} in {rel_path} is missing")
                mod_rel = mod_abs.relative_to(resolved_root)
                expected_partition = server_test_partition(mod_rel.relative_to("server"), mod_name)
                if expected_partition != partition:
                    raise ValueError(
                        f"Consolidated module {mod_rel} ({mod_name}) belongs in {expected_partition}, not {partition}"
                    )
                targets.setdefault(mod_rel.as_posix(), set()).add(partition)
        elif name in ISOLATED_SERVER_TESTS and ISOLATED_SERVER_TESTS[name] != partition:
            raise ValueError(
                f"Isolated target {name} partition mismatch: {ISOLATED_SERVER_TESTS[name]} != {partition}"
            )
    if not targets:
        raise ValueError("No explicit server test targets")
    return targets


@functools.lru_cache(maxsize=8)
def _reverse_server_app_consumers(resolved_root_str: str) -> dict[str, frozenset[str]]:
    """Map repo-relative referenced files to `server/src/**/*.rs` consumers."""
    root = Path(resolved_root_str)
    src_dir = root / "server" / "src"
    if not src_dir.is_dir():
        return {}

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

    for rs_file in sorted(src_dir.rglob("*.rs")):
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
    """Return all transitive `server/src/**/*.rs` files referencing `rel_path`."""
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
                continue
            elif target["kind"] == ["test"]:
                source = Path(target["src_path"]).relative_to(Path(root) / "server")
                partition = server_test_partition(source, target["name"])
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
        arguments = ["--workspace"]
        for excluded in FOUNDATION_EXCLUDED_PACKAGES:
            if excluded in workspace_names:
                arguments += ["--exclude", excluded]
        # The server enables the authentication adapter and the loopback-only
        # test fixtures. Excluding it here otherwise drops their own unit tests.
        if "aidash-integrations" in selected:
            arguments += ["--features", "aidash-integrations/authentication,aidash-integrations/test-support"]
        return [*arguments, "--all-targets"]

    if coverage:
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
