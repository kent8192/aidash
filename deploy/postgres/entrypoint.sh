#!/usr/bin/env bash
set -euo pipefail

if [[ "${1:-}" == -* ]]; then
  set -- postgres "$@"
fi
if [[ "${1:-}" == postgres ]]; then
  set -- postgres -c max_worker_processes=96 "${@:2}"
fi
# Only initdb may provision roles. Never reconfigure an existing cluster.
exec /usr/local/bin/docker-entrypoint.sh "$@"
