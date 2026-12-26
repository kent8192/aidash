#!/usr/bin/env bash
# Restore shared server release binaries (`aidash` and `manage`) from an
# uploaded artifact, verifying BUILD_SHA and SHA256SUMS strictly (ADR 0264).
#
# - Partial downloads, truncated/malformed manifests, checksum corruption, or
#   SHA mismatches are always fatal.
# - Only a completely absent/empty artifact directory (expired artifact on
#   attempt 1 or rerun) falls back to building the exact checkout with
#   CARGO_BUILD_JOBS=1 and swap, after verifying `git rev-parse HEAD`.
#
# Usage: scripts/restore-server-release.sh <artifact-dir> <expected-sha>
set -euo pipefail

dir="${1:?artifact directory is required}"
expected_sha="${2:?expected git SHA is required}"

verify_manifest_exact() {
	local target_dir="$1"
	local sums_name="$2"
	shift 2
	python3 - "$target_dir" "$sums_name" "$@" <<'PY'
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
PY
}

write_manifest_exact() {
	local target_dir="$1"
	local sums_name="$2"
	shift 2
	python3 - "$target_dir" "$sums_name" "$@" <<'PY'
import hashlib
from pathlib import Path
import sys

directory = Path(sys.argv[1])
manifest = directory / sys.argv[2]
lines = []
for name in sys.argv[3:]:
    with (directory / name).open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    lines.append(f"{digest}  {name}")
manifest.write_text("\n".join(lines) + "\n", encoding="utf-8")
PY
}

has_entries=false
if [[ -d "$dir" ]] && find "$dir" -mindepth 1 -maxdepth 1 -print -quit | grep -q .; then
	has_entries=true
fi

if "$has_entries"; then
	for required in BUILD_SHA SHA256SUMS aidash manage; do
		if [[ ! -f "$dir/$required" || -L "$dir/$required" ]]; then
			echo "Incomplete or symlinked server-release-binaries artifact in $dir: $required" >&2
			exit 1
		fi
	done
	unexpected=$(find "$dir" -mindepth 1 -maxdepth 1 ! -name BUILD_SHA ! -name SHA256SUMS ! -name aidash ! -name manage -print -quit)
	if [[ -n "$unexpected" ]]; then
		echo "Unexpected entry in server-release-binaries artifact directory $dir: $unexpected" >&2
		exit 1
	fi
	actual_sha=$(tr -d '[:space:]' < "$dir/BUILD_SHA")
	if [[ "$actual_sha" != "$expected_sha" ]]; then
		echo "server-release-binaries SHA mismatch: artifact=$actual_sha expected=$expected_sha" >&2
		exit 1
	fi
	verify_manifest_exact "$dir" SHA256SUMS aidash manage
	chmod +x "$dir/aidash" "$dir/manage"
	echo "Verified shared server release binaries for $expected_sha."
	exit 0
fi

head_sha=$(git rev-parse HEAD 2>/dev/null || true)
if [[ "$head_sha" != "$expected_sha" ]]; then
	echo "Refused server-release-binaries fallback rebuild: checked-out HEAD (${head_sha:-none}) does not match expected SHA ($expected_sha)." >&2
	exit 1
fi

echo "Shared server-release-binaries artifact absent or expired; rebuilding exact tree for $expected_sha."
export RUSTC_WRAPPER=""
export CARGO_INCREMENTAL="0"
export CARGO_PROFILE_RELEASE_DEBUG="0"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-1}"

if [[ -x scripts/free-ci-runner-disk.sh && ${GITHUB_ACTIONS:-} == true ]]; then
	scripts/free-ci-runner-disk.sh
fi
if [[ -x scripts/setup-ci-swap.sh && ${GITHUB_ACTIONS:-} == true ]]; then
	scripts/setup-ci-swap.sh
fi
if [[ -x scripts/install-ci-protoc.sh && ${GITHUB_ACTIONS:-} == true ]]; then
	scripts/install-ci-protoc.sh
fi

cargo build --locked --release -p aidash-server --bin aidash --bin manage
release=$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"] + "/release")')
mkdir -p "$dir"
cp "$release/aidash" "$release/manage" "$dir/"
printf '%s\n' "$head_sha" > "$dir/BUILD_SHA"
write_manifest_exact "$dir" SHA256SUMS aidash manage
chmod +x "$dir/aidash" "$dir/manage"
echo "Rebuilt server release binaries for $expected_sha."
