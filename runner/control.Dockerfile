FROM rust:1.96-bookworm@sha256:a339861ae23e9abb272cea45dfafde21760d2ce6577a70f8a926153677902663 AS helper-builder
ARG TARGETARCH
ARG CARGO_BUILD_JOBS=2
WORKDIR /build
RUN apt-get update && apt-get install -y --no-install-recommends musl-tools \
    && case "$TARGETARCH" in amd64) arch=x86_64 ;; arm64) arch=aarch64 ;; *) exit 1 ;; esac \
    && echo "$arch-unknown-linux-musl" > /target-triple \
    && rustup target add "$(cat /target-triple)"
COPY crates/aidash-runner-protocol/ crates/aidash-runner-protocol/
COPY crates/aidash-runner-proof/ crates/aidash-runner-proof/
COPY crates/aidash-scratch-archive/ crates/aidash-scratch-archive/
COPY runner/Cargo.toml runner/Cargo.lock runner/cli.rs runner/
COPY runner/crates/ runner/crates/
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    target="$(cat /target-triple)" && cargo build --manifest-path runner/Cargo.toml \
    --locked --release --target "$target" -p aidash-pod-helper --bin aidash-pod-helper \
    && install -s runner/target/"$target"/release/aidash-pod-helper /aidash-pod-helper

FROM scratch AS pod-base
COPY --from=helper-builder /aidash-pod-helper /opt/aidash/aidash-pod-helper
ENTRYPOINT ["/opt/aidash/aidash-pod-helper"]

# Shared trusted image for the Runner, node guard and upstream installer.
# It runs privileged with host PID, containerd and host-root access, so a
# rebuild must not pick up different binaries: the base is pinned by digest and
# packages (curl, util-linux's nsenter) come from one immutable, signed Debian
# archive snapshot at exact versions. Update them together in a reviewed change.
FROM rust:1.96-bookworm@sha256:a339861ae23e9abb272cea45dfafde21760d2ce6577a70f8a926153677902663 AS control-build
WORKDIR /build
COPY crates/aidash-runner-protocol/ crates/aidash-runner-protocol/
COPY crates/aidash-runner-proof/ crates/aidash-runner-proof/
COPY crates/aidash-scratch-archive/ crates/aidash-scratch-archive/
COPY runner/Cargo.toml runner/Cargo.lock runner/python_session.py runner/cli.rs runner/gvisor.json runner/
COPY runner/crates/ runner/crates/
RUN cargo build --locked --release --manifest-path runner/Cargo.toml -p aidash-node-guard -p aidash-runner

FROM python:3.13-slim-bookworm@sha256:2325bb286ec344af3e5898cc224b5844e2707ac6e26b1632516fd3edc84a5e26 AS control
ARG TARGETARCH
ARG KUBECTL_VERSION=v1.37.0
ARG DEBIAN_SNAPSHOT=20261001T000000Z
# Snapshot Release files keep their original Valid-Until; the signature still
# authenticates every index and package.
RUN printf '%s\n' 'Types: deb' "URIs: https://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}" \
       'Suites: bookworm bookworm-updates' 'Components: main' \
       'Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg' '' \
       'Types: deb' "URIs: https://snapshot.debian.org/archive/debian-security/${DEBIAN_SNAPSHOT}" \
       'Suites: bookworm-security' 'Components: main' \
       'Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg' > /etc/apt/sources.list.d/debian.sources \
    && apt-get -o Acquire::Check-Valid-Until=false update \
    && apt-get install -y --no-install-recommends \
       ca-certificates=20250419~deb12u1 curl=7.88.1-10+deb12u15 util-linux=2.38.1-5+deb12u3 \
    && curl -fsSL "https://dl.k8s.io/release/${KUBECTL_VERSION}/bin/linux/${TARGETARCH}/kubectl" -o /usr/local/bin/kubectl \
    && curl -fsSL "https://dl.k8s.io/release/${KUBECTL_VERSION}/bin/linux/${TARGETARCH}/kubectl.sha256" -o /tmp/kubectl.sha256 \
    && echo "$(cat /tmp/kubectl.sha256)  /usr/local/bin/kubectl" | sha256sum --check \
    && chmod 755 /usr/local/bin/kubectl && rm -rf /var/lib/apt/lists/* /tmp/kubectl.sha256
ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
# The pinned gVisor release ships in the image, verified against gvisor.json, so
# a new or recreated Cluster Node installs it without reaching Google's release
# bucket (#394).
COPY runner/gvisor.json /opt/aidash/
COPY --from=control-build /build/runner/target/release/aidash-node-guard /opt/aidash/aidash-node-guard
RUN /opt/aidash/aidash-node-guard gvisor-installer bundle "${TARGETARCH}"
COPY --from=control-build /build/runner/target/release/aidash-runner /opt/aidash/aidash-runner
# Keep python3 and workload_enrol.py solely for _workload.tpl and Enterprise
# activity.py until their migration in #2036.
COPY runner/workload_enrol.py /opt/aidash/
ENTRYPOINT ["/opt/aidash/aidash-runner"]
