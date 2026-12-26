FROM postgres:17-bookworm AS memory-build

# Sources are pinned and checked on both supported architectures.
ARG PGVECTOR_VERSION=0.8.7
# GitHub release downloads sometimes fail with non-standard statuses (HTTP 618)
# that curl does not retry by default, so retry every error with backoff.
# Build against the base image's own server version (#921): headers from a newer
# minor release can reference symbols the image's server does not export.
RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends build-essential ca-certificates curl "postgresql-server-dev-17=${PG_VERSION}"; \
    curl -fsSL --retry 6 --retry-all-errors "https://codeload.github.com/pgvector/pgvector/tar.gz/refs/tags/v${PGVECTOR_VERSION}" -o /tmp/pgvector.tar.gz; \
    echo "cac0b10c360f05b2d521200105ba3697e773d4cd3731f5a915a7e37ebe0bea85  /tmp/pgvector.tar.gz" | sha256sum -c -; \
    tar -xzf /tmp/pgvector.tar.gz -C /tmp; \
    make -C "/tmp/pgvector-${PGVECTOR_VERSION}" -j2 OPTFLAGS=""; \
    make -C "/tmp/pgvector-${PGVECTOR_VERSION}" install DESTDIR=/staging

FROM postgres:17-bookworm AS extensions

# Copy only what the extension install wrote (#921). The build stage's apt may
# upgrade postgresql-17 past the base image, and its core libraries (for example
# plpgsql.so) then need symbols this image's server does not have.
COPY --from=memory-build /staging/usr/lib/postgresql/17/lib/ /usr/lib/postgresql/17/lib/
COPY --from=memory-build /staging/usr/share/postgresql/17/extension/ /usr/share/postgresql/17/extension/

# Apply the supported server profile on every start, including retained PGDATA.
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
