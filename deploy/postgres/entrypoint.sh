#!/usr/bin/env bash
set -euo pipefail

if [[ "${1:-}" == -* ]]; then
  set -- postgres "$@"
fi
if [[ "${1:-}" == postgres ]]; then
  set -- postgres -c max_worker_processes=96 "${@:2}"

  # A retained pre-certificate cluster skips the official init scripts. Prepare
  # its roles over a peer-authenticated Unix socket before exposing TCP.
  if [[ -s ${PGDATA:-}/PG_VERSION && ! -e "$PGDATA/.aidash-workload-roles-v1" &&
        -x /docker-entrypoint-initdb.d/02-roles.sh ]]; then
    source /usr/local/bin/docker-entrypoint.sh
    docker_temp_server_start "$@"
    trap docker_temp_server_stop EXIT
    /docker-entrypoint-initdb.d/02-roles.sh
    docker_temp_server_stop
    trap - EXIT
  fi
fi
exec /usr/local/bin/docker-entrypoint.sh "$@"
