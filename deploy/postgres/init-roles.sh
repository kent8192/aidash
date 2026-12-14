#!/usr/bin/env bash
# Reconcile the application roles and extensions on the available databases.
set -euo pipefail
run() {
  psql --no-psqlrc --quiet -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" "$@"
}

# 01-databases.sql created the other local databases before this script.
# A retained managed cluster can contain just its primary application database.
databases=$(run --dbname postgres -At --set=application_db="$POSTGRES_DB" <<'SQL'
SELECT datname FROM pg_database WHERE datname IN (:'application_db', 'aidash_b', 'aidash_test') ORDER BY datname;
SQL
)
while IFS= read -r database; do
  [[ -n "$database" ]] || continue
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
done <<< "$databases"
touch "$PGDATA/.aidash-workload-roles-v1"
