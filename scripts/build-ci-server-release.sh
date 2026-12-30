#!/usr/bin/env bash
# PR acceptance needs optimized code for the Golden Path deadlines (#404).
# Avoid repeating cross-crate ThinLTO for each binary there, and optimize only the
# dependencies fully: the server crate is the longest step of the whole run, and its
# own code mostly waits on I/O. Release CI and local builds use the shipping profile
# from Cargo.toml.
set -euo pipefail
profile=()
if [[ ${GITHUB_EVENT_NAME:-} == pull_request ]]; then
  # `false` still optimizes across the codegen units of a crate.
  export CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=64
  # Two optimizing threads: with one the server took 98 minutes instead of 77, and with four the
  # runner spent its time swapping and was lost (ADR 0280).
  export CARGO_BUILD_JOBS=2
  profile=(--config 'profile.release.package.aidash-server.opt-level=1')
else
  unset RUSTC # What ships is built without the unstable option of scripts/ci-rustc/rustc.
fi
exec cargo build ${profile[@]+"${profile[@]}"} --locked --release -p aidash-server --bin aidash --bin manage
