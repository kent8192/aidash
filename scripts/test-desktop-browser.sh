#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export RUSTC_WRAPPER=
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-1}"
export RUST_MIN_STACK="${RUST_MIN_STACK:-8388608}"
# Uses disposable Testcontainers services and the installed web Playwright package.
scripts/build-test-postgres.sh
cargo test --locked -p aidash-server --test identity desktop_auth::desktop_consent_in_chromium -- --ignored --exact --nocapture
