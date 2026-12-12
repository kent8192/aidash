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

A Cell-bound Workload uses its local Nodes and shared Tenant data. PostgreSQL
checks the local move fence on writes. Egress also checks it before an
outside effect, including a secret attachment and an open service request. To reach another Node it uses the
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

For channel messages and history, the API server looks up the authenticated
Tenant's Node claims, then checks each candidate Cell for the Thread among
the Nodes it owns. A retained source row cannot answer that query. The
server checks the placement again before opening the authorization lease,
posting or reading messages. It returns 404 for confirmed absence and 503
if an unavailable Cell prevents that confirmation (Issue #751).

The API authenticates a Node-owned bearer on its active Cell. A credential
on a retired copy grants no access. The Tenant Administrator authorizes
issuance and revocation at home, and the active Cell records the change.
Channel reads can continue with the Node's verified policy, a Node-owned
credential and a local delegation chain. Browser sessions and Tenant-wide
credentials need a live authority check at home. Node Instructions still
require a browser or Configurator Mapping. If a required authority check
cannot run, the request fails closed. Writes retain the home lock through
the commit at the Node. Operations that write in both places use separate
transactions.

A TUS upload stays on the original API database. After checking the uploader
and the destination Thread, the API claims the upload for that Thread and
retains the verified blob at the source. The destination registers the same
blob in its local catalog and charges it once. If only the claim commits,
the same uploader can resume on the same Thread. A completed retry returns
the original attachment. Each Cell keeps one reference per shared digest
because its garbage collector cannot observe the other Cell's objects.
These references outlive individual uploads and attachment deletion. Releasing
them requires confirming that no Cell still needs the bytes.

## Moving a Node

Provision the destination's Tenant and permanent name claims, register the
Cell name in the Directory and migrate both groups. Drain workers and any
in-flight outside effects. Run the management command with the migration
identity and the same Deployment settings as the server.

```sh
manage move-node --tenant acme --node example --source default --target second --writers-fenced
manage check-node-copy --tenant acme --node example --source default --target second
```

An optional earlier `stage-node-copy` with the same arguments leaves a fenced
destination and keeps the original placement. The move takes a lock on the
Directory claim, commits a source write fence, then opens a new snapshot.
It refreshes only its own staged copy, pages by primary key and compares row
counts and content hashes. When the Node has searchable memory, it also
compares PGroonga results for a term sampled from the source. The restore
advances sequences and verifies foreign keys before commit.

The Directory switches only after the target has a verified receipt and
a copy of home policy. The source stays fenced. Only after the Directory
commit can the target become active. On interruption keep senders drained
and repeat the same move command. It resumes from the receipts, including
a failure between committing the Directory and activating the destination.
An unrelated or unverified destination is refused.

Use the source generation from the Directory for both staging and moving.
It starts at zero (the default) and advances at each Directory switch.
Keep the same value on retries. For example, to return after the first move,
run the following command.

```sh
manage move-node --tenant acme --node example --source second --target default --generation 1 --writers-fenced
```

The current claim allows reuse of a retired destination. A stale command
cannot move the Node again, even when the Node returns to the original Cell.
At Tenant home the active receipt has a non-expiring lease. No policy copy
or heartbeat is needed there. Retirement clears that lease.

Home transactions publish a durable revision for changes to the authorization
bundle, Registry, Catalog Approvals, Tenant Instructions, approval settings
and execution settings. The API server polls the revision, copies changes
and verifies the result before renewing the local lease. A local clock
started before contacting home bounds freshness. After five seconds without
a successful refresh, local reads still work and the Node fence blocks
writes and service egress until home responds.

CockroachDB and other distributed SQL systems would require establishing
equivalent behavior for PGroonga, pg_jsonschema, pgvector, RLS, PL/pgSQL,
triggers and transaction-scoped advisory locks. Citus and sharding proxies
add distribution-specific restrictions or routing layers for the application
to qualify. Plain PostgreSQL preserves the existing database contract on
each Cell. A database per Tenant would leave one large Tenant at a single
writer's ceiling. Capping a Tenant or Deployment at that ceiling would
exclude the workloads this design serves.
