#!/usr/bin/env bash
# Provision a fresh Workspace database and the optional local test database.
set -euo pipefail
run() {
  psql --no-psqlrc --quiet -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" "$@"
}

databases=("$POSTGRES_DB")
if [[ ${AIDASH_ENROLMENT:-} == compose && $POSTGRES_DB != aidash_test ]]; then
  run --dbname postgres <<'SQL'
SELECT 'CREATE DATABASE aidash_test TEMPLATE template0'
WHERE NOT EXISTS (SELECT FROM pg_database WHERE datname = 'aidash_test')
\gexec
SQL
  databases+=(aidash_test)
fi
for database in "${databases[@]}"; do
  run --dbname "$database" -f /usr/local/share/aidash/workload-roles.sql
  # Default privileges apply only to objects the owner creates afterwards.
  # `aidash migrate` then revokes the server's writes on its ledger.
  run --dbname "$database" <<'SQL'
CREATE EXTENSION IF NOT EXISTS pg_trgm WITH SCHEMA public;
CREATE EXTENSION IF NOT EXISTS vector;
SQL
done
