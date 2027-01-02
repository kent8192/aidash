#!/usr/bin/env bash
# Allow Aidash Desktop in Chromium against a real server and a disposable PostgreSQL.
# AIDASH_BINARY names an aidash program that is already built, with manage beside it.
set -euo pipefail
cd "$(dirname "$0")/.."
binary="${AIDASH_BINARY:-}"
if [[ -z "$binary" ]]; then
  cargo build --locked -p aidash-server --bin aidash --bin manage
  binary=$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"] + "/debug/aidash")')
fi
AIDASH_TEST_POSTGRES_PREBUILT="${AIDASH_TEST_POSTGRES_PREBUILT:-1}" scripts/build-test-postgres.sh
python3 scripts/desktop_consent.py --binary "$binary"
