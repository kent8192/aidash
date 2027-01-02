#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export RUSTC_WRAPPER=
# Bound the release compiler concurrency on the CI runner (ADR 0264).
# Local callers can choose another limit.
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-1}"
# The server, its Workers, PostgreSQL and Chromium share one CI runner. A debug
# build spends most of a request in unoptimized serialization and misses the
# Golden Path's budgets (#404), so keep release optimizations even for PRs that
# omit cross-crate LTO.
if [[ -n "${AIDASH_RELEASE_DIR:-}" && -x "${AIDASH_RELEASE_DIR}/aidash" && -x "${AIDASH_RELEASE_DIR}/manage" ]]; then
  release="$AIDASH_RELEASE_DIR"
else
  scripts/build-ci-server-release.sh
  release=$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"] + "/release")')
fi
AIDASH_TEST_POSTGRES_PREBUILT="${AIDASH_TEST_POSTGRES_PREBUILT:-1}" scripts/build-test-postgres.sh
# Test the actual release artifact before the Golden Path deliberately kills its Worker.
if [[ "${1:-}" != --browser-suite ]]; then
  python3 scripts/e2e_worker_stack.py --binary "$release/aidash"
fi
npm ci --prefix web
# prebuild generates the ignored Rust-owned OpenAPI contract and TypeScript client.
AIDASH_MANAGE_BINARY="$release/manage" npm run build --prefix web
scripts/install-browser.sh
# No argument runs the golden path with its @golden-path browser spec; --browser-suite runs the other live specs.
python3 scripts/golden_path.py --binary "$release/aidash" "$@"
