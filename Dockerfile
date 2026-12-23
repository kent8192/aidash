# syntax=docker/dockerfile:1
# Crates for an offline build. Empty unless the build passes
# `--build-context cargo-vendor=<dir>`, where <dir> holds the output of
# `cargo vendor` and its source configuration as `config.toml`
# (docs/orchestration.md, "Build without network access to crate sources").
FROM scratch AS cargo-vendor

FROM rust:1.96-bookworm AS rust
RUN apt-get update && apt-get install -y --no-install-recommends protobuf-compiler && \
    rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates
COPY server ./server
COPY deploy/postgres/gateway-grants.sql deploy/postgres/workload-roles.sql ./deploy/postgres/
ARG CARGO_PROFILE=release
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/build/target \
    --mount=type=bind,from=cargo-vendor,target=/cargo-vendor \
    if [ -f /cargo-vendor/config.toml ]; then \
      set -- --offline --config /cargo-vendor/config.toml \
        --config 'source.vendored-sources.directory="/cargo-vendor"'; \
    elif [ -n "$(ls -A /cargo-vendor)" ]; then \
      echo "the cargo-vendor build context has no config.toml" >&2; exit 1; \
    else \
      set --; \
    fi && \
    cargo build --locked "$@" --profile "$CARGO_PROFILE" -p aidash-server --bin aidash --bin manage --bin local-dev-db && \
    mkdir -p /out && \
    if [ "$CARGO_PROFILE" = dev ]; then \
      cp target/debug/aidash target/debug/manage target/debug/local-dev-db /out/; \
    else \
      cp "target/$CARGO_PROFILE/aidash" "target/$CARGO_PROFILE/manage" "target/$CARGO_PROFILE/local-dev-db" /out/; \
    fi && \
    /out/aidash openapi > /out/aidash.json

FROM node:24.12.0-bookworm-slim AS web-source
WORKDIR /build/web
COPY web/package.json web/package-lock.json ./
RUN npm ci --ignore-scripts
COPY web ./
COPY --from=rust /out/aidash.json /build/openapi/aidash.json

FROM web-source AS dev-web
RUN npm run generate:api

FROM web-source AS web
RUN npm run generate:api && npx tsc -b && npx vite build

FROM nginxinc/nginx-unprivileged:1.31-alpine3.24 AS frontend
COPY --from=web /build/web/dist /usr/share/nginx/html
COPY deploy/helm/aidash/files/default.conf /etc/nginx/conf.d/default.conf
EXPOSE 8080

# Compose uses this smaller image for the backend development service. The
# frontend runs separately, so editing Rust does not rebuild the web bundle.
FROM debian:bookworm-slim AS dev-backend
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl python3 openssl && \
    rm -rf /var/lib/apt/lists/*
COPY runner/workload_enrol.py deploy/workload/compose-issuer.py /opt/aidash/
RUN mkdir -p /run/aidash/enrolment /run/aidash/bindings/worker /run/aidash/root /run/aidash/trust /run/aidash/workload && chown -R 10001:10001 /run/aidash
COPY --from=rust /out/aidash /usr/local/bin/aidash
COPY --from=rust /out/manage /usr/local/bin/manage
COPY --from=rust /out/local-dev-db /usr/local/bin/local-dev-db
COPY server/migrations /app/server/migrations
COPY deploy/demo-data /app/deploy/demo-data
COPY apps /app/apps
COPY server/settings/base.example.toml /app/server/settings/base.toml
RUN sed -i '/^\[core\]$/a base_dir = "/app/server"' /app/server/settings/base.toml
RUN mkdir -p /var/lib/aidash/memory-recovery /var/lib/aidash/provider-credentials /var/lib/aidash/capabilities /var/lib/aidash/spool && chown -R 10001:10001 /var/lib/aidash
WORKDIR /app/server
USER 10001:10001
ENV AIDASH_LISTEN=0.0.0.0:8080 AIDASH_BASE_DIR=/app/server REINHARDT_SETTINGS_DIR=/app/server/settings
EXPOSE 8080
ENTRYPOINT ["aidash"]
CMD ["serve"]

FROM debian:bookworm-slim AS runtime
LABEL org.opencontainers.image.licenses="Apache-2.0"
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates python3 openssl && \
    rm -rf /var/lib/apt/lists/*
COPY runner/workload_enrol.py deploy/workload/compose-issuer.py /opt/aidash/
RUN mkdir -p /run/aidash/root /run/aidash/trust /run/aidash/workload && chown -R 10001:10001 /run/aidash
COPY --from=rust /out/aidash /usr/local/bin/aidash
COPY --from=rust /out/manage /usr/local/bin/manage
COPY server/migrations /app/server/migrations
COPY deploy/demo-data/structure.json /app/deploy/demo-data/structure.json
COPY apps /app/apps
COPY server/settings/base.example.toml /app/server/settings/base.toml
RUN sed -i '/^\[core\]$/a base_dir = "/app/server"' /app/server/settings/base.toml
COPY --from=web /build/web/dist /app/web
# The published Community image carries its component notice, the standard
# texts of its third-party material and the attribution notices.
COPY LICENSE /usr/share/doc/aidash/LICENSE
COPY LICENSES/Apache-2.0.txt /usr/share/doc/aidash/LICENSES/Apache-2.0.txt
COPY LICENSES/MIT.txt /usr/share/doc/aidash/LICENSES/MIT.txt
COPY LICENSES/OFL-1.1.txt /usr/share/doc/aidash/LICENSES/OFL-1.1.txt
COPY THIRD_PARTY_NOTICES.md /usr/share/doc/aidash/THIRD_PARTY_NOTICES.md
COPY third_party /usr/share/doc/aidash/third_party
RUN mkdir -p /var/lib/aidash/memory-recovery /var/lib/aidash/spool && chown -R 10001:10001 /var/lib/aidash
WORKDIR /app/server
USER 10001:10001
ENV AIDASH_LISTEN=0.0.0.0:8080 AIDASH_WEB_DIR=/app/web AIDASH_BASE_DIR=/app/server REINHARDT_SETTINGS_DIR=/app/server/settings
EXPOSE 8080 8081
STOPSIGNAL SIGTERM
ENTRYPOINT ["aidash"]
CMD ["serve"]
