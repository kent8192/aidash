#!/usr/bin/env bash
# Build the disposable Testcontainers image without Compose's database init script.
set -euo pipefail
cd "$(dirname "$0")/.."
image=aidash-orm-test-postgres:17-pg-jsonschema-0.3.4
archive=${AIDASH_TEST_POSTGRES_ARCHIVE:-}

if [[ -n "$archive" || ${1:-} == --export ]]; then
  if [[ $(git rev-parse HEAD) != "${GITHUB_SHA:?expected checkout SHA}" ]]; then
    echo "Refusing test PostgreSQL image for a different checkout" >&2
    exit 1
  fi
fi

if [[ -n "$archive" ]]; then
  # The download action matches zero files after expiry. Never mask a
  # partial transfer, checksum error or Docker load failure with a rebuild.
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

docker build --target test -f deploy/postgres/Dockerfile -t "$image" .
if [[ ${1:-} == --export ]]; then
  mkdir -p "${2:?export directory}"
  cd "$2"
  docker image save "$image" | gzip -1 >image.tar.gz
  sha256sum image.tar.gz >SHA256SUMS
  printf '%s\n' "$GITHUB_SHA" >BUILD_SHA
fi
