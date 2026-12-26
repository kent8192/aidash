#!/usr/bin/env python3
"""Partition the actual Cargo test targets without omitting new targets."""

import argparse
from collections import deque
import functools
import json
from pathlib import Path
import re
import subprocess
import tomllib

ROOT = Path(__file__).resolve().parents[1]
PARTITIONS = (
    "foundation", "server-unit", "identity", "execution", "persistence",
    "collaboration", "federation", "knowledge-marketplace",
)
SHARDS = (1, 2)
PERSISTENCE = {
    "migrations", "postgres", "reinhardt_persistence", "record_constraints",
    "composite_keys", "startup", "providers", "provider_timeout_persistence",
    "orchestration", "observation",
}


APP_TO_PARTITION = {
    "identity": "identity", "registry": "collaboration",
    "workspaces": "collaboration", "collections": "collaboration",
    "drives": "collaboration", "uploads": "collaboration",
    "federation": "federation", "knowledge": "knowledge-marketplace",
    "marketplace": "knowledge-marketplace", "operations": "execution",
    "execution": "execution",
}


def server_test_partition(source, target):
    app = source.parts[0]
    if app == "execution" and target in PERSISTENCE:
        return "persistence"
    return APP_TO_PARTITION[app]


def manifest_test_partitions(root=ROOT):
    """Resolve declared server targets without running Cargo in the scope job."""
    with (root / "server/Cargo.toml").open("rb") as manifest:
        server = tomllib.load(manifest)
    if server["package"].get("autotests") is not False:
        raise ValueError("Server has implicit test targets; cannot scope from its manifest")
    targets = {}
    for target in server["test"]:
        path = Path("server") / target["path"]
        source = path.relative_to("server/src/apps")
        targets.setdefault(path.as_posix(), set()).add(server_test_partition(source, target["name"]))
    if not targets:
        raise ValueError("No explicit server test targets")
    return targets


_DIRECT_PATH_RE = re.compile(
    r'(?:#\[\s*path\s*=\s*"([^"]+)"\s*\]|\binclude(?:_str|_bytes)?!\s*\(\s*"([^"]+)"\s*\))'
)
_MANIFEST_CONCAT_RE = re.compile(
    r'\binclude(?:_str|_bytes)?!\s*\(\s*concat!\s*\(\s*env!\s*\(\s*"CARGO_MANIFEST_DIR"\s*\)\s*,\s*"([^"]+)"\s*\)\s*\)'
)


@functools.lru_cache(maxsize=4)
def _reverse_server_app_consumers(resolved_root_str: str) -> dict[str, frozenset[str]]:
    """Map repo-relative referenced files to server/src/apps/*.rs consumers."""
    import os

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
    """Return all transitive server/src/apps/**/*.rs files referencing rel_path."""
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
            elif target["kind"] in (["lib"], ["bin"]):
                partition = "server-unit"
            elif target["kind"] == ["test"]:
                source = Path(target["src_path"]).relative_to(root / "server/src/apps")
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--partition", choices=PARTITIONS)
    parser.add_argument("--check", action="store_true")
    parser.add_argument("--coverage", action="store_true")
    args = parser.parse_args()
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=ROOT,
    ))
    partitions = inventory(metadata)
    if args.check or args.partition is None:
        print(json.dumps(partitions, indent=2))
    else:
        print("\n".join(command_arguments(metadata, partitions, args.partition, args.coverage)))


def command_arguments(metadata, partitions, partition, coverage=False):
    selected = {item["package"] for item in partitions[partition]}
    if coverage:
        # Instrument every workspace crate, including libraries called by server tests.
        # Only test execution is restricted; --exclude would also erase its coverage.
        members = set(metadata["workspace_members"])
        arguments = ["--workspace"]
        for package in sorted(metadata["packages"], key=lambda item: item["name"]):
            if package["id"] in members and package["name"] not in selected:
                arguments += ["--exclude-from-test", package["name"]]
    elif partition == "foundation":
        arguments = ["--workspace", "--exclude", "aidash-server"]
    else:
        arguments = ["-p", "aidash-server"]
    if partition == "foundation":
        return [*arguments, "--all-targets"]
    if partition == "server-unit":
        return [*arguments, "--lib", "--bins"]
    for item in sorted(partitions[partition], key=lambda item: item["target"]):
        arguments += ["--test", item["target"]]
    return arguments


if __name__ == "__main__":
    main()
