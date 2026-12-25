#!/usr/bin/env bash
# Build the disposable Testcontainers image without Compose's database init script.
# In CI, workflows prebuild and load the image via `docker/build-push-action`
# (which supplies GHA cache credentials automatically) and set
# `AIDASH_TEST_POSTGRES_PREBUILT=1` (ADR 0269).
set -euo pipefail
cd "$(dirname "$0")/.."
image="aidash-orm-test-postgres:17-pg-jsonschema-0.3.4"
if [[ "${AIDASH_TEST_POSTGRES_PREBUILT:-0}" == "1" ]] && docker image inspect "$image" >/dev/null 2>&1; then
  exit 0
fi
if [[ "${AIDASH_DOCKER_GHA_CACHE:-0}" == "1" ]]; then
  if [[ -z "${ACTIONS_RUNTIME_TOKEN:-}" || ( -z "${ACTIONS_RESULTS_URL:-}" && -z "${ACTIONS_CACHE_URL:-}" ) ]]; then
    echo "AIDASH_DOCKER_GHA_CACHE=1 requires ACTIONS_RUNTIME_TOKEN and ACTIONS_RESULTS_URL/ACTIONS_CACHE_URL (or prebuild with docker/build-push-action)." >&2
    exit 1
  fi
  docker buildx build --target test -f deploy/postgres/Dockerfile \
    --cache-from type=gha,scope=aidash-test-postgres \
    --cache-to type=gha,mode=max,scope=aidash-test-postgres \
    --load -t "$image" .
else
  docker build --target test -f deploy/postgres/Dockerfile \
    -t "$image" .
fi
