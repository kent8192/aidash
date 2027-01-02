#!/usr/bin/env bash
# Hold the real server to its own API definition. CI hands the release programs over; a person
# gets a debug build of this checkout. Needs `bru` on PATH (see server/tests/bruno/README.md).
set -euo pipefail
cd "$(dirname "$0")/.."
export RUSTC_WRAPPER=
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-1}"
if [[ -n "${AIDASH_RELEASE_DIR:-}" && -x "${AIDASH_RELEASE_DIR}/aidash" && -x "${AIDASH_RELEASE_DIR}/manage" ]]; then
  programs="$AIDASH_RELEASE_DIR"
else
  cargo build --locked -p aidash-server --bin aidash --bin manage
  programs=$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"] + "/debug")')
fi
AIDASH_TEST_POSTGRES_PREBUILT="${AIDASH_TEST_POSTGRES_PREBUILT:-1}" scripts/build-test-postgres.sh
python3 scripts/test-bruno-api.py --binary "$programs/aidash" "$@"
