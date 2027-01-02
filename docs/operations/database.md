# Operate the Workspace database

## Start a new installation

1. Provision an empty PostgreSQL database named `aidash_workspace` and a
   separate storage location. Check the database selected by `DATABASE_URL`
   and the storage paths before you start any process.
2. Check the schema history before you provision roles or apply migrations.
   Inspect `pg_catalog.pg_tables` and the migration records. A pre-Workspace
   schema or a different migration history must stop `aidash migrate`,
   `aidash server`, and `aidash worker` with `IncompatibleLegacyDatabase`.
   The check applies even if you change the database name.
3. If a service refuses the target, leave its tables, rows, roles, and files
   untouched. Correct the connection and storage settings. Never reset,
   import, or migrate a previous installation in place.
4. On the new target, provision the roles in
   [workload-roles.sql](../../deploy/postgres/workload-roles.sql).
   Run `aidash migrate` as `aidash_owner`. Give `aidash server` and
   `aidash worker` separate logins as `aidash_server` and `aidash_worker`.
   Keep the owner credentials out of both processes.

## Inspect isolation before admitting work

Run these read-only queries on the new database. Expect two runtime roles
with `rolsuper` and `rolbypassrls` both false. Both require `NOBYPASSRLS`.

```sql
SELECT current_database();
SELECT rolname, rolsuper, rolbypassrls
FROM pg_catalog.pg_roles
WHERE rolname IN ('aidash_server', 'aidash_worker');

SELECT c.relname, a.atttypid::regtype AS workspace_type, a.attnotnull,
       c.relrowsecurity, c.relforcerowsecurity,
       p.policyname, p.permissive, p.roles, p.cmd, p.qual, p.with_check
FROM pg_catalog.pg_class AS c
LEFT JOIN pg_catalog.pg_attribute AS a
  ON a.attrelid = c.oid AND a.attname = 'workspace_id' AND NOT a.attisdropped
LEFT JOIN pg_catalog.pg_policies AS p
  ON p.schemaname = 'public' AND p.tablename = c.relname
WHERE c.relnamespace = 'public'::regnamespace AND c.relkind IN ('r', 'p')
ORDER BY c.relname, p.policyname;
```

Compare every table with the classification in
`server/src/database/classification`. Stop if a table has no classification.
Each Workspace-owned table requires `workspace_id UUID NOT NULL`, both
row security flags set to true, and the `workspace_isolation` policy.
Check the read predicate and write check against the rendered template in
`server/src/database/policy.rs`. Inspect additional policies for wider access.
The source check `python3 scripts/static_checks.py workspace-rls` complements
the checks on the installed database.

Bind the authorized Workspace in the transaction with `SET LOCAL` for
`aidash.scope_mode` set to `workspace` and `aidash.workspace_id` set to its UUID.
Commit or roll back, then reset both settings when the connection returns
to the pool. Only declared scheduler scans can use `system` scope.
Examples include Worker demand, due Duties, and expired leases.
User requests, Agent calls, and Scripts always require Workspace scope.

Test two Workspaces with known IDs. Exercise API reads, writes, Scripts,
background jobs, streams, searches, downloads, and deletion. Repeat after a
commit and a rollback on the same pooled connection. Missing, stale, or
malformed scope must expose and change no rows. A scope error can return
SQLSTATE `WS001`. Treat any cross-Workspace access as a release failure.
See [ADR 0284](../adr/0284-start-with-independent-workspaces-and-a-new-database.md).

## Size the connection pools

The application chart derives PostgreSQL's connection capacity from
`database.postgresMemoryLimit`, `database.sharedBuffersMiB` and
`database.activeBackendMiB`. Match these to the database deployment. The
chart reserves three connections for PostgreSQL superusers, twenty for
jobs and commands, and eight per maximum standalone Egress and Preview
replica. Egress reserves cover the shared group and every configured IP
group, each with an autoscaler maximum of ten. Standalone Preview runs
one replica. Its database work shares the replica's pool of eight.

The chart divides the remaining connections by the sum of maximum server
and Worker replicas, rounds down, and sets `AIDASH_DATABASE_CONNECTION_BUDGET`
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

## Step admission

A worker slot waits before it claims or recovers a Run until the Work pool
can give its step every connection it may hold at once: the Run authority
lease, the step's data connection and one per batched tool call beyond the
first. Steps share the Work pool less `max(3, 30%)` connections kept for
requests and short borrows. With the local budget of 66, Work is 47 and 16
steps run at once at the default Tool Parallelism. `worker_count` is only an
upper bound; startup logs the effective count, and
`aidash_step_admission_wait_seconds` records how long slots waited.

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
