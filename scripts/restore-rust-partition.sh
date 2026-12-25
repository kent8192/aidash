#!/usr/bin/env bash
# Restore a streamed Rust test partition archive, verifying BUILD_SHA and
# SHA-256 checksums strictly without buffering the archive into RAM
# (ADR 0263, ADR 0264).
#
# - Partial downloads, truncated/malformed manifests, checksum corruption, or
#   SHA mismatches are always fatal.
# - Only a completely absent/empty download directory (expired artifact on
#   attempt 1 or retry) authorizes exact-tree rebuild fallback via
#   AIDASH_ALLOW_ARCHIVE_REBUILD=1 after verifying `git rev-parse HEAD`.
#
# Usage: scripts/restore-rust-partition.sh <download-dir> <partition> <expected-sha> <coverage:true|false>
set -euo pipefail

download_dir="${1:?download directory is required}"
partition="${2:?partition name is required}"
expected_sha="${3:?expected git SHA is required}"
coverage="${4:?coverage flag (true|false) is required}"
if [[ "$coverage" != true && "$coverage" != false ]]; then
	echo "Invalid coverage flag '$coverage'; expected true or false" >&2
	exit 2
fi

archive_name="rust-tests-${partition}.tar.gz"
sums_name="rust-tests-${partition}.sha256"

verify_manifest_exact() {
	local target_dir="$1"
	local manifest_name="$2"
	shift 2
	python3 - "$target_dir" "$manifest_name" "$@" <<'PY'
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
    # Test archives can be larger than available RAM on the shard runner.
    with target.open("rb") as source:
        actual_digest = hashlib.file_digest(source, "sha256").hexdigest()
    if actual_digest != seen[name]:
        raise SystemExit(
            f"SHA-256 mismatch for {name}: manifest={seen[name]} actual={actual_digest}"
        )
PY
}

write_env() {
	if [[ -n "${GITHUB_ENV:-}" ]]; then
		printf '%s\n' "$1" >> "$GITHUB_ENV"
	fi
}

has_entries=false
if [[ -d "$download_dir" ]] && find "$download_dir" -mindepth 1 -maxdepth 1 -print -quit | grep -q .; then
	has_entries=true
fi

if "$has_entries"; then
	expected_checksummed=("$archive_name")
	if [[ "$coverage" == true ]]; then
		expected_checksummed+=(cargo-llvm-cov)
	fi
	required_files=(BUILD_SHA "$sums_name" "${expected_checksummed[@]}")
	for required in "${required_files[@]}"; do
		if [[ ! -f "$download_dir/$required" || -L "$download_dir/$required" ]]; then
			echo "Incomplete or symlinked rust-tests-${partition} artifact in $download_dir: $required" >&2
			exit 1
		fi
	done
	find_args=(-mindepth 1 -maxdepth 1 ! -name BUILD_SHA ! -name "$sums_name" ! -name "$archive_name")
	if [[ "$coverage" == true ]]; then
		find_args+=(! -name cargo-llvm-cov)
	fi
	unexpected=$(find "$download_dir" "${find_args[@]}" -print -quit)
	if [[ -n "$unexpected" ]]; then
		echo "Unexpected entry in rust-tests-${partition} artifact directory $download_dir: $unexpected" >&2
		exit 1
	fi
	actual_sha=$(tr -d '[:space:]' < "$download_dir/BUILD_SHA")
	if [[ "$actual_sha" != "$expected_sha" ]]; then
		echo "rust-tests-${partition} SHA mismatch: artifact=$actual_sha expected=$expected_sha" >&2
		exit 1
	fi
	verify_manifest_exact "$download_dir" "$sums_name" "${expected_checksummed[@]}"
	if [[ "$coverage" == true ]]; then
		cargo_bin="${CARGO_HOME:-$HOME/.cargo}/bin"
		mkdir -p "$cargo_bin"
		install -m 755 "$download_dir/cargo-llvm-cov" "$cargo_bin/cargo-llvm-cov"
	fi
	mv "$download_dir/$archive_name" "./$archive_name"
	write_env "AIDASH_ALLOW_ARCHIVE_REBUILD=0"
	echo "Verified rust-tests-${partition} archive for $expected_sha."
	exit 0
fi

head_sha=$(git rev-parse HEAD 2>/dev/null || true)
if [[ "$head_sha" != "$expected_sha" ]]; then
	echo "Refused rust-tests-${partition} fallback rebuild: checked-out HEAD (${head_sha:-none}) does not match expected SHA ($expected_sha)." >&2
	exit 1
fi

echo "Shared rust-tests-${partition} artifact absent or expired; enabling exact-tree rebuild fallback for $expected_sha."
if [[ -x scripts/install-ci-protoc.sh && ${GITHUB_ACTIONS:-} == true ]]; then
	scripts/install-ci-protoc.sh
fi
if [[ "$coverage" == true ]]; then
	command -v cargo-llvm-cov >/dev/null 2>&1 || cargo install cargo-llvm-cov --version 0.8.7 --locked
fi
write_env "AIDASH_ALLOW_ARCHIVE_REBUILD=1"
