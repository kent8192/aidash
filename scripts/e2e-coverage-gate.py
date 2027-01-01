"""Measure Rust production lines covered by E2E tests, unit tests and their union."""

import argparse
import collections
from dataclasses import dataclass
from fnmatch import fnmatch
import os
import posixpath
from pathlib import Path
import re
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
PARTITION_FILE = re.compile(r"rust-(?P<partition>.+)-(?P<shard>\d+)\.lcov$")
# Same scope as codecov.yml: production Rust only.
IGNORED = ("/tests/", "/migrations/")
# `#[cfg(test)]`, `#[cfg(all(test, ...))]` and `#[cfg(any(test, ...))]` items.
# Unit-test builds instrument them, but they are test code, not production code.
TEST_ATTRIBUTE = re.compile(r"^\s*#\[cfg\((test|all\(test\b.*|any\(test\b.*)\)\]\s*$")
OUTLINE_MODULE = re.compile(r"^\s*(pub(\([^)]*\))?\s+)?mod\s+(?P<name>\w+)\s*;")
PATH_ATTRIBUTE = re.compile(r'^\s*#\[path\s*=\s*"(?P<path>[^"]+)"\]')


def relative(path, root):
    """Return the repository-relative path of an LCOV source file.

    CI paths belong to another machine, so this never touches the filesystem
    (resolving /home/... on macOS waits on the automounter).
    """
    text = os.path.normpath(path)
    prefix = os.path.normpath(root) + os.sep
    if text.startswith(prefix):
        return text[len(prefix):]
    for marker in ("/crates/", "/server/"):
        index = text.rfind(marker)
        if index >= 0:
            return text[index + 1:]
    return text


def in_scope(path, excludes):
    if not (path.startswith("crates/") or path.startswith("server/src/")):
        return False
    if any(part in f"/{path}" for part in IGNORED) or path.endswith(("/tests.rs", "_tests.rs")):
        return False
    return not any(fnmatch(path, rule["glob"]) for rule in excludes)


def code_only(line):
    """Drop string and char literals and comments, so their braces do not count."""
    line = re.sub(r'"(\\.|[^"\\])*"', '""', line)
    line = re.sub(r"'(\\.|[^'\\])'", "''", line)
    return line.split("//")[0]


def scan_test_items(text):
    """Return (line numbers of inline cfg(test) items, outline cfg(test) modules).

    Each outline module is `(name, path attribute or None)`. Brace counting is
    approximate (raw strings and block comments are not parsed); it errs toward
    the item's own braces, which rustfmt keeps simple.
    """
    lines = text.splitlines()
    found = set()
    modules = []
    index = 0
    while index < len(lines):
        if not TEST_ATTRIBUTE.match(lines[index]):
            index += 1
            continue
        item = index + 1
        explicit = None
        while item < len(lines) and lines[item].strip().startswith("#["):
            attribute = PATH_ATTRIBUTE.match(lines[item])
            explicit = attribute["path"] if attribute else explicit
            item += 1
        outline = OUTLINE_MODULE.match(lines[item]) if item < len(lines) else None
        if outline:
            # `mod name;` lives in its own file, which is test code as a whole.
            modules.append((outline["name"], explicit))
            index = item + 1
            continue
        depth, opened, end = 0, False, item
        while end < len(lines):
            code = code_only(lines[end])
            depth += code.count("{") - code.count("}")
            opened = opened or "{" in code
            if (opened and depth <= 0) or (not opened and code.rstrip().endswith(";")):
                break
            end += 1
        found.update(range(index + 1, end + 2))
        index = end + 1
    return found, modules


def test_only_lines(text):
    """Return the 1-based line numbers of inline items gated on cfg(test)."""
    return scan_test_items(text)[0]


def module_files(parent, name, explicit):
    """Candidate repository paths of an outline module declared in `parent`."""
    directory = posixpath.dirname(parent)
    if explicit:
        return [posixpath.normpath(posixpath.join(directory, explicit))]
    stem = posixpath.splitext(posixpath.basename(parent))[0]
    base = directory if stem in ("lib", "main", "mod") else posixpath.join(directory, stem)
    return [posixpath.join(base, f"{name}.rs"), posixpath.join(base, name, "mod.rs")]


def test_module_files(sources, root):
    """Files that are cfg(test) modules, plus every file nested under them."""
    excluded = set()
    for source in sources:
        file = Path(root) / source
        if not file.is_file():
            continue
        for name, explicit in scan_test_items(file.read_text())[1]:
            for candidate in module_files(source, name, explicit):
                if (Path(root) / candidate).is_file():
                    excluded.add(candidate)
                    # Its submodules live in the sibling directory of the same stem.
                    excluded.add(posixpath.splitext(candidate)[0] + "/")
    return excluded


def component(path):
    """Group a source into its crate or server app for the report."""
    segments = path.split("/")
    if path.startswith("crates/"):
        return "/".join(segments[:2])
    if path.startswith("server/src/apps/"):
        return "/".join(segments[:4])
    return "server/src"


def read_lcov(path, root, hits):
    """Merge one LCOV file into hits[source][line] = max(count)."""
    source = None
    with open(path) as lcov:
        for line in lcov:
            if line.startswith("SF:"):
                source = relative(line[3:].strip(), root)
            elif line.startswith("DA:") and source is not None:
                number, count = line[3:].split(",")[:2]
                lines = hits[source]
                lines[int(number)] = max(lines.get(int(number), 0), int(count))
            elif line.startswith("end_of_record"):
                source = None


@dataclass
class Coverage:
    total: int = 0
    e2e: int = 0
    unit: int = 0
    combined: int = 0

    def add(self, e2e, unit):
        self.total += len(e2e.keys() | unit.keys())
        e2e_hits = {line for line, count in e2e.items() if count > 0}
        unit_hits = {line for line, count in unit.items() if count > 0}
        self.e2e += len(e2e_hits)
        self.unit += len(unit_hits)
        self.combined += len(e2e_hits | unit_hits)


def measure(parts, config, root=ROOT):
    """Count each (file, line) once, including lines linked by only one test group."""
    unit_partitions = set(config["unit_partitions"])
    excludes = config.get("exclude", [])
    unit = collections.defaultdict(dict)
    e2e = collections.defaultdict(dict)
    for path in sorted(Path(parts).rglob("*.lcov")):
        match = PARTITION_FILE.fullmatch(path.name)
        if not match:
            raise ValueError(f"LCOV file is not named rust-<partition>-<shard>.lcov: {path}")
        read_lcov(path, root, unit if match["partition"] in unit_partitions else e2e)
    if not e2e:
        raise ValueError("No E2E partition LCOV files were found")
    if not unit and "combined_above" in config:
        raise ValueError("No unit partition LCOV files were found")
    components = collections.defaultdict(Coverage)
    sources = e2e.keys() | unit.keys()
    test_modules = test_module_files(sources, root)
    for source in sorted(sources):
        if not in_scope(source, excludes):
            continue
        if source in test_modules or any(
            prefix.endswith("/") and source.startswith(prefix) for prefix in test_modules
        ):
            continue
        file = Path(root) / source
        if file.is_file():
            for number in test_only_lines(file.read_text()):
                e2e[source].pop(number, None)
                unit[source].pop(number, None)
        components[component(source)].add(e2e[source], unit[source])
    overall = Coverage(
        total=sum(row.total for row in components.values()),
        e2e=sum(row.e2e for row in components.values()),
        unit=sum(row.unit for row in components.values()),
        combined=sum(row.combined for row in components.values()),
    )
    if not overall.total:
        raise ValueError("No production lines were found")
    return overall, sorted(components.items(), key=lambda item: item[1].combined - item[1].total)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("parts", help="directory holding rust-<partition>-<shard>.lcov files")
    parser.add_argument("--config", default=Path(__file__).with_name("e2e-coverage.toml"))
    args = parser.parse_args(argv)
    with open(args.config, "rb") as file:
        config = tomllib.load(file)
    overall, components = measure(args.parts, config)
    print(f"{'Component':45s} {'Lines':>7s} {'E2E':>7s} {'Unit':>7s} {'Combined':>9s}")
    for name, row in components:
        if row.total:
            print(f"{name:45s} {row.total:7d} {100 * row.e2e / row.total:6.1f}% "
                  f"{100 * row.unit / row.total:6.1f}% {100 * row.combined / row.total:8.1f}%")
    for label, covered in (("E2E-only", overall.e2e), ("Unit-only", overall.unit),
                           ("Combined", overall.combined)):
        print(f"{label} coverage {covered}/{overall.total} = {100 * covered / overall.total:.3f}%")
    failed = False
    if 100 * overall.e2e < config["threshold"] * overall.total:
        print(f"E2E-only coverage fell below the {config['threshold']}% floor", file=sys.stderr)
        failed = True
    if "combined_above" in config and 100 * overall.combined <= config["combined_above"] * overall.total:
        print(f"Combined coverage must exceed {config['combined_above']}%", file=sys.stderr)
        failed = True
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
