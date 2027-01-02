FROM rust:1.96-bookworm@sha256:a339861ae23e9abb272cea45dfafde21760d2ce6577a70f8a926153677902663 AS inspector-build
WORKDIR /build
COPY crates/aidash-runner-protocol/ crates/aidash-runner-protocol/
COPY crates/aidash-runner-proof/ crates/aidash-runner-proof/
COPY crates/aidash-scratch-archive/ crates/aidash-scratch-archive/
COPY runner/Cargo.toml runner/Cargo.lock runner/cli.rs runner/
COPY runner/crates/ runner/crates/
ARG CARGO_BUILD_JOBS=2
RUN cargo build --locked --release --manifest-path runner/Cargo.toml -p aidash-inspector --bin aidash-inspector

# Bundled image inspection service and feed mirror (ADR 0295).
# ClamAV (GPL-2.0-only) runs unmodified as separate `clamd` and `freshclam`
# processes; `aidash-inspector` communicates only over Unix sockets and never
# links `libclamav`.
FROM docker.io/clamav/clamav:1.5.5_base-debian13-slim@sha256:53d701019bb7f2da04fa01ec31b9752cb3a04b13d14ee43a342b4bc2da81d781 AS runtime
ARG TARGETARCH
ARG SYFT_VERSION=1.58.0
ARG SYFT_SHA256_AMD64=8bf6b1b9f1cd0b9eaca595f8f4b45f5d2815850a5b0f78d31fac0023772d24e8
ARG SYFT_SHA256_ARM64=3d9c44f7ce58599d3bd81461dfec1db79d0df5590485376831b079896448b1e2
ARG GRYPE_VERSION=0.124.0
ARG GRYPE_SHA256_AMD64=eac3d7bfde660dcf286c32da3e470e1dd957fe5fe31bf4b32967587b35fb28fe
ARG GRYPE_SHA256_ARM64=aa47fcf12b17facbb55c7d620ce2eb819e2bc4a2fd3f1b5a67c416532cb5f145
RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates curl openssl python3; \
    case "${TARGETARCH}" in \
        amd64) syft_sha="${SYFT_SHA256_AMD64}"; grype_sha="${GRYPE_SHA256_AMD64}" ;; \
        arm64) syft_sha="${SYFT_SHA256_ARM64}"; grype_sha="${GRYPE_SHA256_ARM64}" ;; \
        *) echo "unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    mkdir -p /tmp/download /opt/aidash /work /feeds; \
    curl -fsSLo /tmp/download/syft.tar.gz \
        "https://github.com/anchore/syft/releases/download/v${SYFT_VERSION}/syft_${SYFT_VERSION}_linux_${TARGETARCH}.tar.gz"; \
    echo "${syft_sha}  /tmp/download/syft.tar.gz" | sha256sum -c -; \
    tar -xzf /tmp/download/syft.tar.gz -C /tmp/download syft; \
    install -m 0755 /tmp/download/syft /usr/local/bin/syft; \
    curl -fsSLo /tmp/download/grype.tar.gz \
        "https://github.com/anchore/grype/releases/download/v${GRYPE_VERSION}/grype_${GRYPE_VERSION}_linux_${TARGETARCH}.tar.gz"; \
    echo "${grype_sha}  /tmp/download/grype.tar.gz" | sha256sum -c -; \
    tar -xzf /tmp/download/grype.tar.gz -C /tmp/download grype; \
    install -m 0755 /tmp/download/grype /usr/local/bin/grype; \
    rm -rf /tmp/download; \
    apt-get purge -y --auto-remove curl; \
    rm -rf /var/lib/apt/lists/*; \
    chown -R 10001:10001 /work /feeds
ENV PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    GRYPE_DB_AUTO_UPDATE=false \
    GRYPE_CHECK_FOR_APP_UPDATE=false \
    SYFT_CHECK_FOR_APP_UPDATE=false
COPY --from=inspector-build /build/runner/target/release/aidash-inspector /opt/aidash/aidash-inspector
COPY runner/workload_enrol.py /opt/aidash/workload_enrol.py
COPY LICENSE /usr/share/doc/aidash/LICENSE
COPY LICENSES /usr/share/doc/aidash/LICENSES
COPY THIRD_PARTY_NOTICES.md /usr/share/doc/aidash/THIRD_PARTY_NOTICES.md
USER 10001:10001
ENTRYPOINT ["/opt/aidash/aidash-inspector"]
CMD ["serve"]
