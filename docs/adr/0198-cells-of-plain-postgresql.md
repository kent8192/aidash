---
status: accepted
---

# Each Node lives in one Cell of plain PostgreSQL

A Deployment can add Cells as its Tenants grow. Each Cell runs PostgreSQL with
the same extensions, NATS and the workers serving its Nodes. The Cell Directory
maps each Tenant to its home Cell and each Node to its Cell. Existing
installations start with one Cell. Nodes keep their addresses when they move.
A caller uses the same Node-to-Node protocol across Cells.

The Directory gives each Cell a permanent DNS-label name of at most 63
characters, starting with `default` for the original Cell. Workload
Certificates carry this name in the subject OU and a DNS SAN, without
certificate name constraints. Each Cell's PostgreSQL accepts that Cell's
certificate names and the Deployment-wide server and migration names.
Only the Deployment's shared API servers and its migration Job read the Directory and hold
in-process pools for several Cells. A worker, Runner, Preview gateway or
Egress gateway connects to exactly one database, its own Cell's. NATS
also belongs to one Cell.

In phase 2 a Cell-bound Workload reads its Nodes, the move fence and the
local copy of Tenant shared data from that Cell. It checks local ownership
and the fence before accepting work. To reach another Node it uses the
Node-to-Node protocol through a shared API server, which resolves the
destination in the Directory. In a single-Cell installation the Directory
and the `default` Cell share a database.

Under decision 23, the Deployment-wide database holds the Cell Directory
and records that belong to no Tenant. These include Deployment-scoped
identities, Deployment Administrator grants and Marketplace offerings
without a Tenant. Each database keeps its own migration ledger.

People, policies, approvals and Registry data have a single authority in the
Tenant's home Cell. A Node keeps its Threads, Runs, work queues and memory
together. Execution records carry their Node and Card identities to preserve
the option of a finer split. One Node must fit in one Cell. Issue #1220 owns
the measurement of that ceiling.

In phase 2, a request carrying only a Thread id takes the Tenant from its
session and asks the Directory for the Cells holding that Tenant's Nodes.
It looks for the Thread within the Tenant on those Cells. Each API process
can cache up to 100,000 Tenant-scoped Thread-to-Node entries, evicting the
least recently used entry first. A Thread's Node is immutable. The server
resolves that Node's current Cell from the Directory for every request.
If every candidate Cell confirms absence, the server can return 404.
If any candidate is unreachable and none returns the Thread, the server
returns 503 because it cannot confirm absence (Issue #751).

A transaction that requires both Tenant and Node state can run only when
their placements agree. Phase 2 supplies the destination's Tenant and
Node reference roots through the Cell's copy of shared Tenant data.
The split reservation for operations such as Generation assignment awaits
a phase 2 ruling before cross-Cell writes are enabled.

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
