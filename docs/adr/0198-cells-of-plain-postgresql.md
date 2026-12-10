---
status: accepted
---

# Each Node lives in one Cell of plain PostgreSQL

A Deployment can add Cells as its Tenants grow. Each Cell runs PostgreSQL with
the same extensions, NATS and the workers serving its Nodes. The Cell Directory
maps each Tenant to its home Cell and each Node to its Cell. Existing
installations start with one Cell. Nodes keep their addresses when they move.
A caller uses the same Node-to-Node protocol across Cells.

People, policies, approvals and Registry data have a single authority in the
Tenant's home Cell. A Node keeps its Threads, Runs, work queues and memory
together. Execution records carry their Node and Card identities to preserve
the option of a finer split. One Node must fit in one Cell. Issue #1220 owns
the measurement of that ceiling.

Before enabling a second Cell, exercise a Node move between two independent
PostgreSQL groups. Fence its writers, apply the same migration graph on the
destination, copy the Node's data and verify row counts, content digests and
search results before switching its Directory entry. Logical replication
does not copy DDL or advance sequences. Subscriber indexes are maintained
while ordinary triggers do not fire during apply. Derived records and
sequence allocation therefore need explicit handling.

CockroachDB and other distributed SQL systems would require establishing
equivalent behavior for PGroonga, pg_jsonschema, pgvector, RLS, PL/pgSQL,
triggers and transaction-scoped advisory locks. Citus and sharding proxies
add distribution-specific restrictions or routing layers for the application
to qualify. Plain PostgreSQL preserves the existing database contract on
each Cell. A database per Tenant would leave one large Tenant at a single
writer's ceiling. Capping a Tenant or Deployment at that ceiling would
exclude the workloads this design serves.
