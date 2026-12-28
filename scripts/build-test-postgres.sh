#!/usr/bin/env bash
# Build or restore the disposable Testcontainers image without Compose's database init script.
# In CI, the single `build-test-postgres` producer prebuilds with GHA layer cache
# and exports a verified archive (`--export`); database shards restore that
# archive (`AIDASH_TEST_POSTGRES_ARCHIVE`) before any prebuilt shortcut (#2416, ADR 0269).
set -euo pipefail
cd "$(dirname "$0")/.."
image="aidash-orm-test-postgres:17-pg-jsonschema-0.3.4"
archive="${AIDASH_TEST_POSTGRES_ARCHIVE:-}"

if [[ -n "$archive" || ${1:-} == --export ]]; then
  if [[ $(git rev-parse HEAD) != "${GITHUB_SHA:?expected checkout SHA}" ]]; then
    echo "Refusing test PostgreSQL image for a different checkout" >&2
    exit 1
  fi
fi

if [[ -n "$archive" ]]; then
  # The download action matches zero files after expiry. Never mask a
  # partial transfer, checksum error or Docker load failure with a rebuild
  # or a prebuilt-tag shortcut.
  entries=""
  if [[ -e "$archive" ]]; then
    entries=$(ls -A "$archive")
  fi
  if [[ -z "$entries" ]]; then
    echo "Test PostgreSQL artifact absent. Building from the verified checkout."
  else
    (
      cd "$archive"
      if [[ $(cat BUILD_SHA) != "$GITHUB_SHA" ]]; then
        echo "Test PostgreSQL SHA mismatch" >&2
        exit 1
      fi
      sha256sum image.tar.gz | cmp - SHA256SUMS
      docker image load --input image.tar.gz
      docker image inspect "$image" >/dev/null
      rm image.tar.gz
    )
    exit 0
  fi
fi

if [[ "${AIDASH_TEST_POSTGRES_PREBUILT:-0}" == "1" ]] && docker image inspect "$image" >/dev/null 2>&1; then
  :
elif [[ "${AIDASH_DOCKER_GHA_CACHE:-0}" == "1" ]]; then
  if [[ -z "${ACTIONS_RUNTIME_TOKEN:-}" || ( -z "${ACTIONS_RESULTS_URL:-}" && -z "${ACTIONS_CACHE_URL:-}" ) ]]; then
    echo "AIDASH_DOCKER_GHA_CACHE=1 requires ACTIONS_RUNTIME_TOKEN and ACTIONS_RESULTS_URL/ACTIONS_CACHE_URL (or prebuild with docker/build-push-action)." >&2
    exit 1
  fi
  docker buildx build --target test -f deploy/postgres/Dockerfile \
    --cache-from type=gha,scope=aidash-test-postgres \
    --cache-to type=gha,mode=max,scope=aidash-test-postgres \
    --load -t "$image" .
else
  docker build --target test -f deploy/postgres/Dockerfile -t "$image" .
fi

if [[ ${1:-} == --export ]]; then
  mkdir -p "${2:?export directory}"
  cd "$2"
  docker image save "$image" | gzip -1 >image.tar.gz
  sha256sum image.tar.gz >SHA256SUMS
  printf '%s\n' "$GITHUB_SHA" >BUILD_SHA
fi
