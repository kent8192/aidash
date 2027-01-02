FROM rust:1.96-bookworm AS tools
WORKDIR /build
COPY crates/aidash-runner-protocol/ crates/aidash-runner-protocol/
COPY crates/aidash-runner-proof/ crates/aidash-runner-proof/
COPY crates/aidash-scratch-archive/ crates/aidash-scratch-archive/
COPY runner/ runner/
ARG CARGO_BUILD_JOBS=2
RUN cargo build --manifest-path runner/Cargo.toml --locked --release -p aidash-sandbox-tools

FROM python:3.13-slim-bookworm@sha256:2325bb286ec344af3e5898cc224b5844e2707ac6e26b1632516fd3edc84a5e26 AS runtime
ARG TARGETARCH
# Official release artifacts, pinned by version and SHA-256 (per architecture).
ARG NODE_VERSION=22.23.3
ARG NODE_SHA256_AMD64=df450af89261115ef9f9e3830c3eeb2cc9213b63c720b1af623cb5dcbe2e02de
ARG NODE_SHA256_ARM64=a44aeb94849a299b22df10b9e622ec2f605c2183501bc40590705131de7c740f
ARG UV_VERSION=0.14.0
ARG UV_SHA256_AMD64=5ef099434875a9c9178db4c6d058b829f9b0619aaf9258ee38dec848acc216b9
ARG UV_SHA256_ARM64=8c02faed8eca1fba99194a9ee56c4795ff78d894bb28559cc2898257d7a88fef
ARG DENO_VERSION=2.9.8
ARG DENO_SHA256_AMD64=e890975bc2549807bbcc0b584ffafda72cc7c93349dd99c80483dd784f6c4609
ARG DENO_SHA256_ARM64=d49596c20b9788cf8f5d8ddf644103d4bde56ed239753f0bdb92ba9361d51905
# Node.js LTS (npm, npx), uv (uvx), and Deno run against the image's Python only.
# poppler-utils draws `file_read` page images (sandbox tools, #1168); poppler-data
# carries the CJK character maps those pages need.
RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates curl git xz-utils poppler-utils poppler-data build-essential; \
    case "${TARGETARCH}" in \
        amd64) node_arch=x64; node_sha="${NODE_SHA256_AMD64}"; uv_arch=x86_64; uv_sha="${UV_SHA256_AMD64}"; deno_arch=x86_64; deno_sha="${DENO_SHA256_AMD64}" ;; \
        arm64) node_arch=arm64; node_sha="${NODE_SHA256_ARM64}"; uv_arch=aarch64; uv_sha="${UV_SHA256_ARM64}"; deno_arch=aarch64; deno_sha="${DENO_SHA256_ARM64}" ;; \
        *) echo "unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    mkdir -p /tmp/download /opt/node; \
    curl -fsSLo /tmp/download/node.tar.xz "https://nodejs.org/dist/v${NODE_VERSION}/node-v${NODE_VERSION}-linux-${node_arch}.tar.xz"; \
    echo "${node_sha}  /tmp/download/node.tar.xz" | sha256sum -c -; \
    tar -xJf /tmp/download/node.tar.xz -C /opt/node --strip-components=1 --no-same-owner; \
    ln -s /opt/node/bin/node /usr/local/bin/node; \
    ln -s /opt/node/bin/npm /usr/local/bin/npm; \
    ln -s /opt/node/bin/npx /usr/local/bin/npx; \
    curl -fsSLo /tmp/download/uv.tar.gz "https://github.com/astral-sh/uv/releases/download/${UV_VERSION}/uv-${uv_arch}-unknown-linux-gnu.tar.gz"; \
    echo "${uv_sha}  /tmp/download/uv.tar.gz" | sha256sum -c -; \
    tar -xzf /tmp/download/uv.tar.gz -C /tmp/download --strip-components=1; \
    install -m 0755 /tmp/download/uv /tmp/download/uvx /usr/local/bin/; \
    curl -fsSLo /tmp/download/deno.zip "https://github.com/denoland/deno/releases/download/v${DENO_VERSION}/deno-${deno_arch}-unknown-linux-gnu.zip"; \
    echo "${deno_sha}  /tmp/download/deno.zip" | sha256sum -c -; \
    python -c "import zipfile; zipfile.ZipFile('/tmp/download/deno.zip').extractall('/tmp/download')"; \
    install -m 0755 /tmp/download/deno /usr/local/bin/deno; \
    rm -rf /tmp/download; \
    apt-get purge -y --auto-remove curl; \
    rm -rf /var/lib/apt/lists/*
ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
ENV UV_PYTHON_DOWNLOADS=never UV_PYTHON=/usr/local/bin/python
COPY runner/requirements.lock /opt/aidash/requirements.lock
RUN pip install --no-cache-dir --require-hashes -r /opt/aidash/requirements.lock
COPY runner/browser/state.mjs /opt/aidash/browser/
COPY --from=tools /build/runner/target/release/aidash-sandbox-tools /opt/aidash/aidash-sandbox-tools
# Accept probe.py or admission_probe.py from the selected sandbox source.
COPY runner/[ap]*robe.py /opt/aidash/
# Prefer admission_probe.py when both entry points are present.
RUN cd /opt/aidash && if [ -f admission_probe.py ]; then mv -f admission_probe.py probe.py; fi && test -f probe.py
RUN cd /opt/aidash && mkdir -p ipython/profile_default/security ipython/profile_default/startup ipython/profile_default/log ipython/profile_default/pid
COPY runner/isolated_worker.py runner/profile_io.py runner/journal_access.py runner/journal_client.py runner/script_exec.py runner/script_launch.py runner/extract.py runner/documents.py runner/render_office.py runner/install.py /opt/aidash/
ENV PYTHONPATH=/opt/aidash/sdk/python
ENV DENO_DIR=/opt/aidash/deno-cache
COPY runner/sdk/python/aidash /opt/aidash/sdk/python/aidash
COPY runner/sdk/ts /opt/aidash/sdk/ts
COPY runner/sdk/bin/aidash /opt/aidash/sdk/bin/aidash
RUN set -eux; \
    site_packages="$(python -c 'import sysconfig; print(sysconfig.get_paths()["purelib"])')"; \
    cp -r /opt/aidash/sdk/python/aidash "${site_packages}/aidash"; \
    chmod 0755 /opt/aidash/sdk/bin/aidash; \
    ln -sf /opt/aidash/sdk/bin/aidash /usr/local/bin/aidash; \
    mkdir -p "${DENO_DIR}"; \
    deno cache /opt/aidash/sdk/ts/aidash/mod.ts; \
    chmod -R a+rX /opt/aidash/sdk "${DENO_DIR}" "${site_packages}/aidash"
WORKDIR /work
USER 10000:10000
# Task Pods, admission and isolated profiles supply their own command.
CMD ["/bin/false"]

# All published variants inherit the admission probe, SDK and unprivileged user.
FROM runtime AS base
LABEL org.aidash.environment="base"

FROM base AS data-science
USER root
COPY runner/scipy.lock /opt/aidash/scipy.lock
RUN pip install --no-cache-dir --require-hashes --no-deps -r /opt/aidash/scipy.lock && pip check
USER 10000:10000
LABEL org.aidash.environment="data-science"

FROM base AS office
USER root
WORKDIR /
# Anthropic's Office Skills run in the same Scratch Space as the generated files.
ENV NODE_PATH=/opt/aidash/office/node_modules
COPY runner/office/package.json runner/office/package-lock.json /opt/aidash/office/
COPY runner/office/anthropic-skills.tar.gz /tmp/anthropic-office-skills.tar.gz
RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends \
        libreoffice-writer libreoffice-impress libreoffice-calc python3-uno \
        fonts-liberation fonts-noto-cjk fonts-dejavu-core pandoc zip; \
    rm -rf /var/lib/apt/lists/*; \
    cd /opt/aidash/office; \
    npm ci --omit=dev --ignore-scripts --no-audit --no-fund; \
    rm -rf /root/.npm; \
    echo 'a1bd587cb0ec76df7c05ccab48a630391538a27e380d1578486fdb924ba3128f  /tmp/anthropic-office-skills.tar.gz' | sha256sum -c -; \
    mkdir 6e83444ffacecd38b93d1be8381967de84a427f6; \
    tar -xzf /tmp/anthropic-office-skills.tar.gz -C 6e83444ffacecd38b93d1be8381967de84a427f6; \
    rm /tmp/anthropic-office-skills.tar.gz
WORKDIR /work
USER 10000:10000
LABEL org.aidash.environment="office"

# The default deployment also needs document rendering during browser sessions.
FROM office AS browser
USER root
WORKDIR /
# Agent Browser (ADR 0163): headed Chromium on a virtual display, the pinned Playwright MCP driving it
# over CDP, and a noVNC screen for Browser Handovers. Versions come from browser/package-lock.json, so
# the Playwright MCP, playwright-core and the Chromium build that `playwright install` fetches stay in step.
ENV PLAYWRIGHT_BROWSERS_PATH=/opt/playwright-browsers
COPY runner/browser/package.json runner/browser/package-lock.json /opt/playwright-mcp/
RUN set -eux; \
    cd /opt/playwright-mcp; \
    npm ci --omit=dev --ignore-scripts --no-audit --no-fund; \
    ./node_modules/.bin/playwright install --with-deps --no-shell chromium; \
    rm -rf "${PLAYWRIGHT_BROWSERS_PATH}"/ffmpeg-*; \
    apt-get install -y --no-install-recommends xvfb x11vnc websockify novnc python3-requests; \
    rm -rf /var/lib/apt/lists/* /root/.npm /tmp/*
WORKDIR /work
USER 10000:10000
LABEL org.aidash.environment="browser"
