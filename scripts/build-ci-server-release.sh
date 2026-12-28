#!/usr/bin/env bash
# PR acceptance needs optimized code for the Golden Path deadlines (#404).
# Avoid repeating cross-crate ThinLTO for each binary there. Release CI and
# local builds use the shipping profile from Cargo.toml.
set -euo pipefail
if [[ ${GITHUB_EVENT_NAME:-} == pull_request ]] || {
  [[ ${GITHUB_EVENT_NAME:-} == workflow_dispatch ]] &&
  [[ ${GITHUB_REF:-} != refs/heads/main ]] &&
  [[ ${GITHUB_REF:-} != refs/heads/release/* ]] &&
  [[ ${GITHUB_REF:-} != refs/tags/* ]]
}; then
  export CARGO_PROFILE_RELEASE_LTO=false
fi
exec cargo build --locked --release -p aidash-server --bin aidash --bin manage
