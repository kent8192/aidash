#!/usr/bin/env bash
# Build the disposable Testcontainers image without Compose's database init script.
# In CI (AIDASH_DOCKER_GHA_CACHE=1), use Docker Buildx with GitHub Actions cache
# so shards do not rebuild Groonga/PGroonga/pgvector from scratch (ADR 0263).
set -euo pipefail
cd "$(dirname "$0")/.."
image="aidash-orm-test-postgres:17-pg-jsonschema-0.3.4"
if [[ "${AIDASH_DOCKER_GHA_CACHE:-0}" == "1" ]]; then
  docker buildx build --target test -f deploy/postgres/Dockerfile \
    --cache-from type=gha,scope=aidash-test-postgres \
    --cache-to type=gha,mode=max,scope=aidash-test-postgres \
    --load -t "$image" .
else
  docker build --target test -f deploy/postgres/Dockerfile \
    -t "$image" .
fi
