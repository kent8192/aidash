#!/usr/bin/env bash
# Cargo passes the compiler first. Leave probes and other crates untouched.
set -eu
if [[ -x /usr/bin/time && ${2:-} == --crate-name && ${3:-} == aidash_server ]]; then
  exec /usr/bin/time -a -o "$SERVER_RSS_LOG" -f 'aidash_server peak RSS KiB=%M elapsed=%e exit=%x' "$@"
fi
exec "$@"
