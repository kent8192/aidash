#!/usr/bin/env bash
set -euo pipefail
# Keep the official image's data-directory ownership rules for retained PVCs.
source /usr/local/bin/docker-entrypoint.sh
docker_setup_env
docker_create_db_directories
if [[ $(id -u) == 0 ]]; then
  install -o postgres -g postgres -d -m 0700 /run/aidash/workload
  if [[ ${AIDASH_ENROLMENT:-} == compose ]]; then
    chown postgres:postgres /run/aidash/enrolment
  fi
  # Kubernetes gives the enrolment token to the Pod's fsGroup. gosu would drop that group.
  groups=$({ id -G postgres; id -G; } | tr ' ' '\n' | grep -vx 0 | sort -un | paste -sd, -)
  export HOME=~postgres
  exec setpriv --reuid=postgres --regid=postgres --groups="$groups" python3 /opt/aidash/postgres.py "$@"
fi
exec python3 /opt/aidash/postgres.py "$@"
