# Operating PostgreSQL connections

The application chart derives PostgreSQL's connection capacity from
`database.postgresMemoryLimit`, `database.sharedBuffersMiB` and
`database.activeBackendMiB`. Match these to the database deployment. The
chart reserves three connections for PostgreSQL superusers, twenty for
jobs and commands, and eight per maximum standalone Egress and Preview
replica. Egress reserves cover the shared group and every configured IP
group, each with an autoscaler maximum of ten. Standalone Preview runs
one replica. Its database work shares the replica's pool of eight.

The chart divides the remaining connections by the sum of server and
worker replicas, rounds down, and sets `AIDASH_DATABASE_CONNECTION_BUDGET`
on each server and worker. Helm refuses an allocation below twelve
connections per process.

Each process uses three pools. Control receives an eighth, at least two,
for state transitions and locks; no unit of work holds one of its
connections while it waits (ADR 0153). Recovery receives 15%, rounded up,
for maintenance. Work receives the rest for requests, searches,
restoration, uploads and worker steps. One connection of the budget stays
outside the pools: it confirms that the backend of a lost transaction ended
when every pool is in use. Startup reports all three pool sizes and warns when
their deployment-wide total exceeds the live PostgreSQL setting. Local and
Compose processes use a default budget of 66, the sum of the former pool
maxima on the normal startup path and that connection.

Atomic transaction submissions use Work for the authority transaction they
hold while waiting for peer preflight. Federation protocol route lookup and
inbound admission use Control so peer preflight can proceed when Work is
full.

## Step Admission

A worker slot waits before it claims or recovers a Run until the Work pool
can give its step every connection it may hold at once: the Run authority
lease, the step's data connection and one per batched tool call beyond the
first. Steps share the Work pool less `max(3, 30%)` connections kept for
requests and short borrows. With the local budget of 66, Work is 47 and 16
steps run at once at the default Tool Parallelism. `worker_count` is only an
upper bound; startup logs the effective count, and
`aidash_step_admission_wait_seconds` records how long slots waited.

## Database fair share

Each Work pool enters pressure above 80% usage and clears it below 70%.
It divides its size by the number of Tenants with active Work borrows,
rounds down, and gives each Tenant a share of at least one operation.
During pressure, the first borrow of an operation waits if it would take
the Tenant over its share. The queue serves eligible Tenants round-robin
and returns HTTP 503 `database_fair_share` after ten seconds if the Tenant
is still over share. The response names the pool size and the current share.

Later borrows in the same operation still use Work pool connections.
They bypass the admission queue so an authority lease can coexist with a
worker step transaction or a serial knowledge search read. Direct SQLx
access to the Work pool also bypasses the gate and is bounded by the
driver's pool size and acquisition timeout.

System work uses the same Work slots and contributes to pool usage. It
queues as one lane and is excluded from the Tenant share calculation.
Control and Recovery have no per-Tenant admission. An acquisition timeout
returns HTTP 503 `database_pool_busy` with the pool name and its size.

## PostgreSQL memory sizing

The application and GCP Environment charts derive PostgreSQL's
`max_connections` from the container memory limit. They subtract
`shared_buffers` and reserve 25% of the limit for other PostgreSQL memory
and workload variation. They divide the remaining memory by the active
backend allowance and round down. The default 8 GiB memory limit, 256 MiB of shared buffers and 10 MiB
per backend yield 588 connections. The backend allowance rounds up the
peak observed in the local PostgreSQL 17 benchmark with both pgvector and
PGroonga loaded. The PostgreSQL memory request is 256 MiB. Local Kubernetes
uses the same calculation from its container memory limit.

## Task Layer checkpoint downgrade

Before reversing execution/0303 or execution/0301, stop admission, drain
workers and pause all writers. Back up the database and the snapshot store
together. From a deployment scope that sees every tenant, run

```sql
SELECT tenant, layer_id, id, kind, digest
FROM public.execution_layer_checkpoints
WHERE kind <> 'stint' OR stint_id IS DISTINCT FROM id
   OR pod_id IS NULL OR pod_generation IS NULL;
```

If any rows appear, keep the current release. A copy cannot cross 0303.
A final snapshot has no legacy Stint and some checkpoints have no Pod.
Draining workers cannot reconstruct those identities. The first reverse
operation of 0301 repeats the check under an exclusive lock and aborts the
transaction on incompatible data. Do not delete snapshots or fabricate
Stints to force a downgrade. If earlier migrations have already been
reversed, migrate forward to the current head before restarting writers.
For an emergency return to the older release, restore the matched
pre-upgrade database and snapshot backup in an isolated environment,
retain the current data, and reconcile subsequent work before cutover.
