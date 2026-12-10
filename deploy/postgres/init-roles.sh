#!/usr/bin/env bash
# Create passwordless roles and the required extensions on new installations.
set -euo pipefail
run() {
  psql --no-psqlrc --quiet -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" "$@"
}

# 01-databases.sql created the other local databases before this script.
for database in "$POSTGRES_DB" aidash_b aidash_test; do
  run --dbname "$database" -f /usr/local/share/aidash/workload-roles.sql
  # Default privileges apply only to objects the owner creates afterwards.
  # `aidash migrate` then revokes the server's writes on its ledger.
  run --dbname "$database" <<'SQL'
CREATE EXTENSION IF NOT EXISTS pg_jsonschema WITH SCHEMA public;
CREATE EXTENSION IF NOT EXISTS vector;
SQL
  # PGroonga's crash-safe worker starts asynchronously in each database. Only
  # its documented preparing state is retried, each time on a fresh backend.
  for attempt in $(seq 1 300); do
    if output=$(run --dbname "$database" \
      -c "CREATE EXTENSION IF NOT EXISTS pgroonga" \
      -c "SELECT pgroonga_command('io_flush')" 2>&1 >/dev/null); then
      break
    fi
    if [[ "$output" != *"pgroonga_crash_safer is preparing"* || "$attempt" == 300 ]]; then
      echo "$output" >&2
      exit 1
    fi
    sleep 0.1
  done
done
