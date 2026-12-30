"""Verify the exact SHA-256 manifest of a downloaded CI artifact (ADR 0264)."""

import hashlib
from pathlib import Path
import re
import sys

directory = Path(sys.argv[1])
manifest = directory / sys.argv[2]
expected = sys.argv[3:]
line_re = re.compile(r"^([0-9a-fA-F]{64}) [ \*]([^\s/]+)$")

seen: dict[str, str] = {}
for lineno, raw in enumerate(manifest.read_text(encoding="utf-8").splitlines(), 1):
    if not raw.strip():
        continue
    m = line_re.match(raw)
    if not m:
        raise SystemExit(f"Invalid checksum manifest entry in {manifest}:{lineno}: {raw!r}")
    digest, name = m.group(1).lower(), m.group(2)
    if name in (".", "..") or "/" in name or "\\" in name:
        raise SystemExit(f"Disallowed path in checksum manifest {manifest}:{lineno}: {name!r}")
    if name in seen:
        raise SystemExit(f"Duplicate entry in checksum manifest {manifest}:{lineno}: {name!r}")
    seen[name] = digest

expected_set = set(expected)
actual_set = set(seen.keys())
if actual_set != expected_set:
    missing = sorted(expected_set - actual_set)
    extra = sorted(actual_set - expected_set)
    raise SystemExit(
        f"Checksum manifest {manifest} entries mismatch expected files (missing={missing}, extra={extra})"
    )

for name in expected:
    target = directory / name
    if not target.is_file() or target.is_symlink():
        raise SystemExit(f"Expected regular file missing or symlinked: {target}")
    with target.open("rb") as stream:
        actual_digest = hashlib.file_digest(stream, "sha256").hexdigest()
    if actual_digest != seen[name]:
        raise SystemExit(
            f"SHA-256 mismatch for {name}: manifest={seen[name]} actual={actual_digest}"
        )
