#!/usr/bin/env bash
# Restore a streamed Rust test partition archive, verifying BUILD_SHA and
# SHA256 checksums strictly (ADR 0264).
#
# - Partial downloads, checksum corruption, or SHA mismatches are always fatal.
# - Only a completely absent/empty download directory (expired artifact on
#   attempt 1 or retry) authorizes exact-tree rebuild fallback via
#   AIDASH_ALLOW_ARCHIVE_REBUILD=1.
#
# Usage: scripts/restore-rust-partition.sh <download-dir> <partition> <expected-sha> <coverage:true|false>
set -euo pipefail

download_dir="${1:?download directory is required}"
partition="${2:?partition name is required}"
expected_sha="${3:?expected git SHA is required}"
coverage="${4:?coverage flag (true|false) is required}"

archive_name="rust-tests-${partition}.tar.gz"
sums_name="rust-tests-${partition}.sha256"

sha256_verify() {
	local sums_file="$1"
	if command -v sha256sum >/dev/null 2>&1; then
		sha256sum -c "$sums_file"
	else
		shasum -a 256 -c "$sums_file"
	fi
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
	required_files=(BUILD_SHA "$archive_name" "$sums_name")
	if [[ "$coverage" == true ]]; then
		required_files+=(cargo-llvm-cov)
	fi
	for required in "${required_files[@]}"; do
		if [[ ! -f "$download_dir/$required" ]]; then
			echo "Incomplete rust-tests-${partition} artifact in $download_dir: missing $required" >&2
			exit 1
		fi
	done
	actual_sha=$(tr -d '[:space:]' < "$download_dir/BUILD_SHA")
	if [[ "$actual_sha" != "$expected_sha" ]]; then
		echo "rust-tests-${partition} SHA mismatch: artifact=$actual_sha expected=$expected_sha" >&2
		exit 1
	fi
	(cd "$download_dir" && sha256_verify "$sums_name")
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

echo "Shared rust-tests-${partition} artifact absent or expired; enabling exact-tree rebuild fallback for $expected_sha."
if [[ -x scripts/install-ci-protoc.sh && ${GITHUB_ACTIONS:-} == true ]]; then
	scripts/install-ci-protoc.sh
fi
if [[ "$coverage" == true ]]; then
	command -v cargo-llvm-cov >/dev/null 2>&1 || cargo install cargo-llvm-cov --version 0.8.7 --locked
fi
write_env "AIDASH_ALLOW_ARCHIVE_REBUILD=1"
