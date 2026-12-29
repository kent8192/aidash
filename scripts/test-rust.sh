#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
# Match hosted 4-vCPU concurrency; shared template databases eliminate CPU starvation (ADR 0269).
export RUST_TEST_THREADS="${RUST_TEST_THREADS:-4}"
# Local cleanup protocol fixtures authenticate through the normal runner resolver.
# This non-secret token belongs only to the owned test process and its HTTP stub.
export AIDASH_COMMAND_CLEANUP_TEST_TOKEN=aidash-command-cleanup-fixture
coverage=false
archive_mode=
clean_test_binaries=false
partition=all
test_filter=
spool_test_root=
shard=
capability_test_root=
shard_runner=
test_env_state=
test_env_bin=
test_env_profraw=
cleanup() {
  local status=$?
  if [[ -n "$test_env_state" ]]; then
    if [[ -n "$test_env_bin" && -x "$test_env_bin" ]] &&
       LLVM_PROFILE_FILE="${test_env_profraw:-/dev/null}" "$test_env_bin" stop --state-file "$test_env_state"; then
      rm -f "$test_env_state"
    else
      printf 'Test environment cleanup failed; state retained at %s\n' "$test_env_state" >&2
      ((status != 0)) || status=1
    fi
  fi
  [[ -z "$test_env_profraw" ]] || rm -f "$test_env_profraw"
  [[ -z "$capability_test_root" ]] || rm -rf "$capability_test_root"
  [[ -z "$spool_test_root" ]] || rm -rf "$spool_test_root"
  [[ -z "$shard_runner" ]] || rm -f "$shard_runner"
  trap - EXIT
  exit "$status"
}
trap cleanup EXIT
while (($#)); do
  case "$1" in
    --build-library|--build-archive|--run-archive) archive_mode=${1#--}; shift ;;
    --clean-test-binaries) clean_test_binaries=true; shift ;;
    --coverage) coverage=true; shift ;;
    --partition) partition="${2:?a partition name is required}"; shift 2 ;;
    --filter)
      if [[ -n "$test_filter" || -z "${2:-}" || "$2" == -* ]]; then
        echo "Expected a single test name substring after --filter" >&2
        exit 2
      fi
      test_filter=$2
      shift 2 ;;
    --shard) shard="${2:?a shard number is required}"; shift 2 ;;
    *) echo 'Usage: scripts/test-rust.sh [--coverage] [--build-library|--build-archive|--run-archive] [--clean-test-binaries] [--partition NAME] [--shard NUMBER] [--filter NAME]' >&2; exit 2 ;;
  esac
done
# Preserve local sccache on non-coverage runs; clear RUSTC_WRAPPER only for llvm-cov (ADR 0269).
if "$coverage"; then
  export RUSTC_WRAPPER=
fi
if [[ -n "$test_filter" ]] && { [[ "$partition" != server-unit || -n "$archive_mode" || -n "$shard" ]] || "$coverage" || "$clean_test_binaries"; }; then
  echo "--filter requires a local, unsharded server-unit run without coverage or archives" >&2
  exit 2
fi
if [[ -n "$archive_mode" ]]; then
  if [[ "$partition" == all ]] ||
     [[ "$archive_mode" != run-archive && -n "$shard" ]] ||
     [[ "$archive_mode" == build-library && "$partition" == foundation ]] ||
     [[ "$archive_mode" == run-archive && -z "$shard" ]]; then
    echo "Archive builds require a named partition and only runs take a shard" >&2
    exit 2
  fi
  archive="$PWD/rust-tests-$partition.tar.gz"
  # A queued job or failed-job rerun can outlive the producer's artifact.
  # Only allow rebuild fallback when explicitly authorized by
  # restore-rust-partition.sh (or a rerun attempt) (ADR 0269, ADR 0264).
  if [[ "$archive_mode" == run-archive && ! -e "$archive" &&
        ( ${GITHUB_RUN_ATTEMPT:-1} -gt 1 || "${AIDASH_ALLOW_ARCHIVE_REBUILD:-0}" == 1 ) ]]; then
    echo "Archive expired. Rebuilding $partition for shard $shard with locked dependencies."
    archive_mode=
  fi
fi
if [[ -n "$archive_mode" ]]; then
  if "$coverage"; then
    export CARGO_TARGET_DIR="${AIDASH_COVERAGE_TARGET_DIR:-$PWD/target/llvm-cov}"
    export CARGO_BUILD_BUILD_DIR="$CARGO_TARGET_DIR"
    coverage_env=$(cargo llvm-cov show-env --sh)
    eval "$coverage_env"
  else
    export CARGO_TARGET_DIR="${AIDASH_ARCHIVE_TARGET_DIR:-$PWD/target/ci-archive}"
    export CARGO_BUILD_BUILD_DIR="$CARGO_TARGET_DIR"
  fi
fi
# Server async state machines (conductor, core capabilities, settlement,
# federation, and semantic worker turns) exceed 8-16 MiB of stack on Linux,
# especially under llvm-cov. Foundation crates stay within 8 MiB.
if [[ "$partition" != foundation ]]; then
  export RUST_MIN_STACK="${RUST_MIN_STACK:-33554432}"
else
  export RUST_MIN_STACK="${RUST_MIN_STACK:-8388608}"
fi
if [[ "$partition" != foundation ]]; then
  # Bound concurrent code generation for every aidash-server partition (ADR 0264, #1865).
  export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-1}"
  printf 'Server partition (%s) compiler jobs: %s\n' "$partition" "$CARGO_BUILD_JOBS"
fi
if [[ -n "$shard" ]]; then
  [[ "$partition" != all ]] || { echo 'A shard needs a named partition' >&2; exit 2; }
  shard_count=$(python3 scripts/rust-test-partitions.py --partition "$partition" --shard-count)
  [[ "$shard" =~ ^[1-9][0-9]*$ && "$shard" -le "$shard_count" ]] || {
    echo "Rust test shard of $partition must be between 1 and $shard_count" >&2
    exit 2
  }
  export AIDASH_RUST_TEST_SHARD="$shard" AIDASH_RUST_TEST_SHARD_COUNT="$shard_count"
fi
if [[ -n "$shard" && -z "$archive_mode" ]]; then
  export AIDASH_RUST_TEST_SHARD_RUNNER="$PWD/scripts/rust-test-shard.py"
  # Cargo runner strings split on spaces. An owned wrapper in /tmp also handles
  # workspace paths containing spaces without changing user Cargo configuration.
  shard_runner=$(mktemp /tmp/aidash-rust-shard.XXXXXX)
  cat > "$shard_runner" <<'SHARD_RUNNER'
#!/bin/sh
exec python3 "$AIDASH_RUST_TEST_SHARD_RUNNER" "$@"
SHARD_RUNNER
  chmod +x "$shard_runner"
  rust_host=$(rustc -vV | sed -n 's/^host: //p')
  runner_key="CARGO_TARGET_$(printf '%s' "$rust_host" | tr '[:lower:]-' '[:upper:]_')_RUNNER"
  export "$runner_key=$shard_runner"
fi
if [[ "$archive_mode" == build-library ]]; then
  # Compile the server library that every server partition links, through the smallest
  # test target that needs it. Nothing else of the server's size compiles beside it, so
  # the caller may give this step every core (ADR 0280).
  cargo test --locked --no-run -p aidash-server --test page_reading
  exit 0
fi
test_args=(--workspace --all-targets)
if [[ -n "$test_filter" ]]; then
  test_args=(-p aidash-server --lib -- "$test_filter")
elif [[ "$partition" != all && "$archive_mode" != run-archive ]]; then
  test_args=()
  partition_args=(--partition "$partition")
  "$coverage" && [[ -z "$archive_mode" ]] && partition_args+=(--coverage)
  while IFS= read -r argument; do
    test_args+=("$argument")
  done < <(python3 scripts/rust-test-partitions.py "${partition_args[@]}")
  # A process-substitution failure must never fall back to unscoped cargo test.
  ((${#test_args[@]})) || exit 2
fi
if [[ "$archive_mode" == build-archive ]]; then
  if [[ "$partition" == server-unit ]]; then
    # Leave out the fixtures that would compile the server a second time (ADR 0280).
    if [[ -n "${CARGO_ENCODED_RUSTFLAGS:-}" ]]; then
      export CARGO_ENCODED_RUSTFLAGS+=$'\x1f--cfg\x1faidash_library_tests'
    else
      export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }--cfg aidash_library_tests"
    fi
  fi
  build_flags=()
  "$clean_test_binaries" && build_flags+=(--clean-test-binaries)
  python3 scripts/rust-test-archive.py build "${build_flags[@]}" "$archive" -- "${test_args[@]}"
  exit 0
fi
if [[ "$archive_mode" == run-archive ]]; then
  python3 scripts/rust-test-archive.py extract "$archive"
fi
if [[ "$partition" != foundation ]]; then
  # Default file Tools and explicit Host packages need an admitted deployment.
  # This profile owns only disposable test storage and never enables a host runner.
  if [[ -z "${AIDASH_CAPABILITY_PROFILE:-}" ]]; then
    capability_test_root=$(mktemp -d "${TMPDIR:-/tmp}/aidash-rust-profile.XXXXXX")
    export AIDASH_CAPABILITY_PROFILE="$capability_test_root/profile.json"
    python3 - "$capability_test_root" <<'PY_PROFILE'
import json
import pathlib
import sys
root = pathlib.Path(sys.argv[1])
(root / "profile.json").write_text(json.dumps({"admission": True, "storage": str(root / "storage"), "outbound_origins": ["https://example.com"]}))
PY_PROFILE
  fi
  # ADR 0246: media verified before egress is spooled to disk. Without a spool
  # such inference refuses, as it does in production, so tests get a disposable one.
  if [[ -z "${AIDASH_WORKER_SPOOL_DIR:-}" ]]; then
    spool_test_root=$(mktemp -d "${TMPDIR:-/tmp}/aidash-rust-spool.XXXXXX")
    export AIDASH_WORKER_SPOOL_DIR="$spool_test_root"
    export AIDASH_WORKER_SPOOL_MAX_BYTES="${AIDASH_WORKER_SPOOL_MAX_BYTES:-1073741824}"
  fi
  scripts/build-test-postgres.sh

  # Start one shared PostgreSQL (and NATS except for server-unit) container for
  # the entire partition run so every test binary reuses one container and one
  # on-demand migrated template database (ADR 0269).
  if [[ -z "${AIDASH_TEST_POSTGRES_URL:-}" ]]; then
    if [[ "$archive_mode" == run-archive ]]; then
      manifest_env=$(python3 - "$CARGO_TARGET_DIR/tests.json" <<'PY_ENV'
import json, pathlib, sys
data = json.loads(pathlib.Path(sys.argv[1]).read_text())
print(data.get("test_env_bin") or "")
PY_ENV
)
      if [[ -n "$manifest_env" && -x "$CARGO_TARGET_DIR/$manifest_env" ]]; then
        test_env_bin="$CARGO_TARGET_DIR/$manifest_env"
      fi
    elif [[ -d crates/aidash-test-infra ]]; then
      target_dir=$(cargo metadata --locked --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
      cargo build --locked -p aidash-test-infra --bin aidash-test-env
      if [[ -x "$target_dir/debug/aidash-test-env" ]]; then
        test_env_bin="$target_dir/debug/aidash-test-env"
      fi
    fi
    if [[ -n "$test_env_bin" ]]; then
      test_env_state=$(mktemp "${TMPDIR:-/tmp}/aidash-test-env.XXXXXX")
      test_env_profraw=$(mktemp "${TMPDIR:-/tmp}/aidash-test-env-profraw.XXXXXX")
      env_flags=(start --state-file "$test_env_state")
      if [[ "$partition" == server-unit ]]; then
        env_flags+=(--no-nats)
      fi
      env_exports=$(AIDASH_TEST_ENV_OWNER_PID=$$ LLVM_PROFILE_FILE="$test_env_profraw" "$test_env_bin" "${env_flags[@]}")
      eval "$env_exports"
    fi
  fi
fi
if "$coverage"; then
    mkdir -p coverage
    coverage_target_dir="${AIDASH_COVERAGE_TARGET_DIR:-$PWD/target/llvm-cov}"
    coverage_file=coverage/rust.lcov
    [[ "$partition" == all ]] || coverage_file="coverage/rust-$partition.lcov"
    [[ -z "$shard" ]] || coverage_file="${coverage_file%.lcov}-$shard.lcov"
    if [[ "$archive_mode" == run-archive ]]; then
      python3 scripts/rust-test-archive.py run-extracted
      test_args=(report)
    else
      test_args=(--locked --no-fail-fast "${test_args[@]}")
    fi
    CARGO_TARGET_DIR="$coverage_target_dir" cargo llvm-cov "${test_args[@]}" --lcov \
      --ignore-filename-regex '(/tests/|/migrations/|/([^/]*_)?tests\.rs$)' --output-path "$coverage_file"
    test -s "$coverage_file"
else
  if [[ "$archive_mode" == run-archive ]]; then
    python3 scripts/rust-test-archive.py run-extracted
  else
    cargo test --locked --no-fail-fast "${test_args[@]}"
  fi
fi
