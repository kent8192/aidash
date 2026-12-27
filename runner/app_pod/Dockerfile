FROM python:3.13-slim-bookworm@sha256:2325bb286ec344af3e5898cc224b5844e2707ac6e26b1632516fd3edc84a5e26
ARG TARGETARCH
# Official Deno 2.x release artifacts from github.com/denoland/deno/releases,
# pinned by version and SHA-256 checksum for both amd64 and arm64.
ARG DENO_VERSION=2.9.8
ARG DENO_SHA256_AMD64=e890975bc2549807bbcc0b584ffafda72cc7c93349dd99c80483dd784f6c4609
ARG DENO_SHA256_ARM64=d49596c20b9788cf8f5d8ddf644103d4bde56ed239753f0bdb92ba9361d51905

RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates curl unzip; \
    case "${TARGETARCH}" in \
        amd64) deno_arch=x86_64; deno_sha="${DENO_SHA256_AMD64}" ;; \
        arm64) deno_arch=aarch64; deno_sha="${DENO_SHA256_ARM64}" ;; \
        *) echo "unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    mkdir -p /tmp/download; \
    curl -fsSLo /tmp/download/deno.zip "https://github.com/denoland/deno/releases/download/v${DENO_VERSION}/deno-${deno_arch}-unknown-linux-gnu.zip"; \
    echo "${deno_sha}  /tmp/download/deno.zip" | sha256sum -c -; \
    unzip -q /tmp/download/deno.zip -d /tmp/download; \
    install -m 0755 /tmp/download/deno /usr/local/bin/deno; \
    rm -rf /tmp/download; \
    apt-get purge -y --auto-remove curl unzip; \
    rm -rf /var/lib/apt/lists/*; \
    mkdir -p /app/pkg /opt/aidash/app_pod

# Read-only rootfs compatibility: mount a writable tmpfs at /tmp at runtime so
# Deno's cache directory (DENO_DIR), temporary files (TMPDIR), and the private
# supervisor<->host Unix socket stay off the immutable container filesystem.
# Bundled tools use the same launcher and Aidash SDK as in a Task Pod.
ENV PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    TMPDIR=/tmp \
    DENO_DIR=/tmp/deno-dir \
    AIDASH_APP_PKG_DIR=/app/pkg \
    AIDASH_API_URL=http://api.aidash.internal/

COPY runner/script_exec.py runner/script_launch.py /opt/aidash/
COPY runner/sdk/python/aidash /opt/aidash/sdk/python/aidash
COPY runner/sdk/ts /opt/aidash/sdk/ts
COPY runner/app_pod/supervisor.py runner/app_pod/host.ts runner/app_pod/receive.py runner/app_pod/call_tool.py /opt/aidash/app_pod/
WORKDIR /opt/aidash/app_pod
USER 10000:10000
EXPOSE 8080
ENTRYPOINT ["python3", "-I", "/opt/aidash/app_pod/supervisor.py"]
