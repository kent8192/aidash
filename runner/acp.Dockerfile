# syntax=docker/dockerfile:1
# The same pinned bundle runs sign-in jobs and supplies Execution Pod adapters.
# The trusted Execution Pod container has a scratch root, so control must be static.
FROM rust:1.96-bookworm AS acp
COPY crates/aidash-runner-protocol/ /build/crates/aidash-runner-protocol/
WORKDIR /build/crates/aidash-integrations/acp
COPY crates/aidash-integrations/acp/ ./
ARG CARGO_BUILD_JOBS=4
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    apt-get update && apt-get install -y --no-install-recommends musl-tools cmake && \
    target="$(uname -m)-unknown-linux-musl" && rustup target add "$target" && \
    env "CC_$(echo "$target" | tr - _)=musl-gcc" cargo build --target "$target" --locked --release --features process --bin aidash-acp && \
    install -s "target/$target/release/aidash-acp" /aidash-acp

FROM node:22-bookworm-slim@sha256:be979e5523c76fa4d5ca4ebd3099078f220aa47ec39c48ad5b5df9314debd6eb AS adapters
WORKDIR /opt/aidash/adapters
COPY runner/acp/package.json runner/acp/package-lock.json ./
RUN npm ci --omit=dev --ignore-scripts --no-audit --no-fund && npm cache clean --force

# Pin each Linux glibc build by the versioned release URL and the SHA-512
# published in Google's CLI update manifest.
FROM adapters AS antigravity
ARG TARGETARCH
ARG AGY_RELEASE=1.6.7-6098544143237120
ARG AGY_AMD64_SHA512=2de21550d8eebf98b21e7c5bbb430dadece3dc66a1ae021cab3feeab2fe42b76fc5729f446f4d7158f645225034b78465dcbdbcda4b7cab20500744de58fba6b
ARG AGY_ARM64_SHA512=07912ba513449f8804faf28dccf258482a104121f1c661f517f61dba1518533abcccef3451ef7b0463648a7260745ef2f088964a1c2de82d9727aacbab57eddd
RUN set -eux; \
    case "${TARGETARCH}" in \
        amd64) platform=x64; archive=cli_linux_x64.tar.gz; digest="${AGY_AMD64_SHA512}" ;; \
        arm64) platform=arm; archive=cli_linux_arm64.tar.gz; digest="${AGY_ARM64_SHA512}" ;; \
        *) echo "unsupported Antigravity architecture: ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates curl; \
    curl -fsSLo /tmp/agy.tar.gz "https://storage.googleapis.com/antigravity-public/antigravity-cli/${AGY_RELEASE}/linux-${platform}/${archive}"; \
    printf '%s  %s\n' "${digest}" /tmp/agy.tar.gz | sha512sum --check; \
    tar -xOzf /tmp/agy.tar.gz antigravity > /tmp/agy; \
    install -D -m 0755 /tmp/agy /out/agy; \
    printf '%s\n' "$AGY_RELEASE" > /out/agy.version

FROM adapters AS job-base
# `python3` runs the stdio MCP servers of Agent Plugins on its standard library,
# of which `python3-minimal` lacks even `json`.
RUN apt-get update && \
    apt-get install -y --no-install-recommends \
        ca-certificates git python3 && \
    rm -rf /var/lib/apt/lists/* && \
    install -d -o 10000 -g 10000 -m 0700 /profile /session /work /context /run/aidash-acp-exec /run/aidash-acp-stage
COPY --from=antigravity /out/agy.version /opt/aidash/adapters/agy.version
COPY --from=acp /aidash-acp /usr/local/bin/aidash-acp
RUN install -d -m 0755 /opt/aidash/forward-bin && \
    ln -sf /usr/local/bin/aidash-acp /opt/aidash/forward-bin/sh && \
    ln -sf /usr/local/bin/aidash-acp /opt/aidash/forward-bin/bash && \
    ln -sf /usr/local/bin/aidash-acp /opt/aidash/forward-bin/zsh
COPY --from=antigravity /out/agy /opt/aidash/adapters/node_modules/.bin/agy
COPY --chmod=0755 runner/acp/open-login-browser.cjs /opt/aidash/adapters/node_modules/.bin/login/xdg-open
USER 10000:10000
WORKDIR /work
ENTRYPOINT ["/usr/local/bin/aidash-acp"]
CMD ["/opt/aidash/adapters/node_modules/.bin", "/profile", "/work"]

# Non-production acceptance target (ADR 0295 S7): replaces only the three ACP
# binaries with the deterministic fixture agent so scripted cluster acceptance
# tests Pod lifecycle, isolation, checkpoints, and faults without vendor access.
FROM job-base AS acceptance
USER root
COPY --chmod=0755 runner/acp/fixture-agent.cjs /opt/aidash/adapters/fixture-agent.cjs
RUN ln -sf /opt/aidash/adapters/fixture-agent.cjs /opt/aidash/adapters/node_modules/.bin/claude-agent-acp && \
    ln -sf /opt/aidash/adapters/fixture-agent.cjs /opt/aidash/adapters/node_modules/.bin/codex-acp && \
    ln -sf /opt/aidash/adapters/fixture-agent.cjs /opt/aidash/adapters/node_modules/.bin/agy
USER 10000:10000

# Keep production `job` as the final (default) stage so an untargeted
# `docker build -f runner/acp.Dockerfile .` can never publish `acceptance`.
FROM job-base AS job
