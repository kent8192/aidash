#!/usr/bin/env bash
# PR acceptance needs optimized code for the Golden Path deadlines (#404).
# Avoid repeating cross-crate ThinLTO for each binary there, and optimize only the
# dependencies fully: the server crate is the longest step of the whole run, and its
# own code mostly waits on I/O. Release CI and local builds use the shipping profile
# from Cargo.toml.
set -euo pipefail
profile=()
if [[ ${GITHUB_EVENT_NAME:-} == pull_request ]]; then
  export CARGO_PROFILE_RELEASE_LTO=false
  # Only one crate here needs the runner's whole memory, so jobs cannot stack up. One
  # job would also give rustc one code generation thread (ADR 0280).
  export CARGO_BUILD_JOBS=4
  profile=(--config 'profile.release.package.aidash-server.opt-level=1')
fi
exec cargo build ${profile[@]+"${profile[@]}"} --locked --release -p aidash-server --bin aidash --bin manage
