#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export RUSTC_WRAPPER=
# Bound the release compiler concurrency on the CI runner (ADR 0264).
# Local callers can choose another limit.
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-1}"
# Two Nodes, their workers, PostgreSQL and Chromium share one CI runner. A
# debug build spends most of a Tenant subject's request in unoptimized
# authorization and serialization and misses the Golden Path's budgets (#404),
# so keep release optimizations even for PRs that omit cross-crate LTO.
if [[ -n "${AIDASH_RELEASE_DIR:-}" && -x "${AIDASH_RELEASE_DIR}/aidash" && -x "${AIDASH_RELEASE_DIR}/manage" ]]; then
  release="$AIDASH_RELEASE_DIR"
else
  scripts/build-ci-server-release.sh
  release=$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"] + "/release")')
fi
# Test the actual release artifact before the Golden Path deliberately restarts Workers.
if [[ "${1:-}" != --browser-suite ]]; then
  env -u RUST_MIN_STACK python3 scripts/e2e_worker_stack.py --binary "$release/aidash"
fi
npm ci --prefix web
# prebuild generates the ignored Rust-owned OpenAPI contract and TypeScript client.
AIDASH_MANAGE_BINARY="$release/manage" npm run build --prefix web
scripts/install-browser.sh
# No argument runs the golden path with its @golden-path browser specs; --browser-suite runs the rest of the browser suite after the setup alone.
python3 scripts/golden_path.py --binary "$release/aidash" "${@:---dashboard}"
