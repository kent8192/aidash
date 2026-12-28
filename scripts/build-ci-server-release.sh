#!/usr/bin/env bash
# PR acceptance needs optimized code for the Golden Path deadlines (#404).
# Avoid repeating cross-crate ThinLTO for each binary there. Release CI and
# local builds use the shipping profile from Cargo.toml.
set -euo pipefail
if [[ ${GITHUB_EVENT_NAME:-} == pull_request ]]; then
  export CARGO_PROFILE_RELEASE_LTO=false
fi
exec cargo build --locked --release -p aidash-server --bin aidash --bin manage
