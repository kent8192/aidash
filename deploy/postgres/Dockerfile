FROM postgres:17-bookworm AS memory-build

# Sources are pinned and checked on both supported architectures.
ARG PGVECTOR_VERSION=0.8.7
ARG PGROONGA_VERSION=4.0.9
ARG GROONGA_VERSION=16.1.2
# GitHub release downloads sometimes fail with non-standard statuses (HTTP 618)
# that curl does not retry by default, so retry every error with backoff.
# Build against the base image's own server version (#921): headers from a newer
# minor release can reference symbols the image's server does not export.
RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends build-essential ca-certificates curl pkg-config "postgresql-server-dev-17=${PG_VERSION}" liblz4-dev libzstd-dev zlib1g-dev libmsgpack-dev meson ninja-build ruby; \
    curl -fsSL --retry 6 --retry-all-errors "https://codeload.github.com/pgvector/pgvector/tar.gz/refs/tags/v${PGVECTOR_VERSION}" -o /tmp/pgvector.tar.gz; \
    echo "cac0b10c360f05b2d521200105ba3697e773d4cd3731f5a915a7e37ebe0bea85  /tmp/pgvector.tar.gz" | sha256sum -c -; \
    curl -fsSL --retry 6 --retry-all-errors "https://github.com/groonga/groonga/releases/download/v${GROONGA_VERSION}/groonga-${GROONGA_VERSION}.tar.gz" -o /tmp/groonga.tar.gz; \
    echo "33133af34e8770522c5e80096eb6d94ec88c530201aec81ad430ad7073f9320a  /tmp/groonga.tar.gz" | sha256sum -c -; \
    curl -fsSL --retry 6 --retry-all-errors "https://github.com/pgroonga/pgroonga/releases/download/${PGROONGA_VERSION}/pgroonga-${PGROONGA_VERSION}.tar.gz" -o /tmp/pgroonga.tar.gz; \
    echo "7d9fd0d8380ef0e807683c30ea25934e0bf5cfdc9553ad17a5907b620e0cbf72  /tmp/pgroonga.tar.gz" | sha256sum -c -; \
    tar -xzf /tmp/groonga.tar.gz -C /tmp; \
    cd "/tmp/groonga-${GROONGA_VERSION}"; \
    ./configure --prefix=/usr --disable-document --without-mecab --disable-static; \
    make -j2; make install; \
    tar -xzf /tmp/pgvector.tar.gz -C /tmp; \
    make -C "/tmp/pgvector-${PGVECTOR_VERSION}" -j2 OPTFLAGS=""; \
    make -C "/tmp/pgvector-${PGVECTOR_VERSION}" install DESTDIR=/staging; \
    tar -xzf /tmp/pgroonga.tar.gz -C /tmp; \
    meson setup /tmp/pgroonga-build "/tmp/pgroonga-${PGROONGA_VERSION}" --buildtype=release -Dmessage_pack=enabled; \
    meson compile -C /tmp/pgroonga-build -j2; \
    meson install -C /tmp/pgroonga-build --destdir /staging

FROM postgres:17-bookworm AS extensions

# Copy only what the extension installs wrote (#921). The build stage's apt may
# upgrade postgresql-17 past the base image, and its core libraries (for example
# plpgsql.so) then need symbols this image's server does not have.
COPY --from=memory-build /staging/usr/lib/postgresql/17/lib/ /usr/lib/postgresql/17/lib/
COPY --from=memory-build /staging/usr/share/postgresql/17/extension/ /usr/share/postgresql/17/extension/
COPY --from=memory-build /usr/lib/libgroonga* /usr/lib/
# Crash-safer resets PGroonga WAL positions; its WAL implementation requires
# MessagePack at build time and the matching shared library at runtime.
RUN apt-get update && (apt-get install -y --no-install-recommends liblz4-1 libzstd1 libmsgpackc2 || apt-get install -y --no-install-recommends liblz4-1 libzstd1 libmsgpack-c2) && rm -rf /var/lib/apt/lists/* && ldconfig

ARG PG_JSONSCHEMA_VERSION=0.3.4

RUN set -eux; \
    case "$(dpkg --print-architecture)" in \
      amd64) asset="pg_jsonschema-v${PG_JSONSCHEMA_VERSION}-pg17-amd64-linux-gnu.deb"; \
             checksum="4c339c178a7396b4076fb1eb5ffe3430bafd3d5f92fb6c917ad49860237db6c9" ;; \
      arm64) asset="pg_jsonschema-v${PG_JSONSCHEMA_VERSION}-pg17-arm64-linux-gnu.deb"; \
             checksum="312f3b6b7b0e9f4d55c1ecd7b16c774da62482869e64745594b8c0f8af753414" ;; \
      *) echo "unsupported architecture: $(dpkg --print-architecture)" >&2; exit 1 ;; \
    esac; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates curl; \
    curl --fail --location --silent --show-error --retry 6 --retry-all-errors \
      "https://github.com/supabase/pg_jsonschema/releases/download/v${PG_JSONSCHEMA_VERSION}/${asset}" \
      --output /tmp/pg_jsonschema.deb; \
    echo "${checksum}  /tmp/pg_jsonschema.deb" | sha256sum --check --status; \
    dpkg --install /tmp/pg_jsonschema.deb; \
    rm /tmp/pg_jsonschema.deb; \
    apt-get purge -y --auto-remove curl; \
    rm -rf /var/lib/apt/lists/*

# Apply the supported recovery profile on every start, including retained PGDATA.
COPY --chmod=0755 deploy/postgres/entrypoint.sh /usr/local/bin/aidash-postgres-entrypoint
ENTRYPOINT ["aidash-postgres-entrypoint"]
CMD ["postgres"]

# Integration fixtures create their own databases and execute the migration graph.
FROM extensions AS test

FROM extensions AS runtime
COPY scripts/init-db.sql /docker-entrypoint-initdb.d/01-databases.sql
COPY --chmod=0755 deploy/postgres/init-roles.sh /docker-entrypoint-initdb.d/02-roles.sh
RUN apt-get update && apt-get install -y --no-install-recommends python3 openssl && rm -rf /var/lib/apt/lists/*
RUN install -d -o 10001 -g 10001 /run/aidash/trust
COPY runner/workload_enrol.py /opt/aidash/workload_enrol.py
COPY deploy/postgres/start.py /opt/aidash/postgres.py
COPY deploy/postgres/workload-roles.sql /usr/local/share/aidash/workload-roles.sql
COPY --chmod=0755 deploy/postgres/start.sh /usr/local/bin/aidash-workload-postgres
# The official init requires this switch for a passwordless bootstrap superuser.
# start.py supplies the active peer-only local and certificate-only TCP HBA.
ENV POSTGRES_HOST_AUTH_METHOD=trust POSTGRES_INITDB_ARGS="--auth-host=reject"
ENTRYPOINT ["aidash-workload-postgres"]
CMD []
