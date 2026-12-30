# Aidash migration history

This history creates the database of Tenants and their Workspaces (ADR 0284,
ADR 0285). It starts from an empty PostgreSQL 17 database and needs no extension.
It neither adopts nor converts a database of an earlier release: those had another
schema under another history, which remains in Git before this directory was
replaced.

| App          | What it creates                                                                                                                           |
| ------------ | ----------------------------------------------------------------------------------------------------------------------------------------- |
| `workspaces` | The scope functions, Tenants and Workspaces with their members and invitations, files, Duties                                             |
| `identity`   | People and sign-in, the credential store, Connections, plan connections and external Agent profiles                                       |
| `registry`   | The Tenant Registry of Models, Skills, Script tools, Agents and Plugins, the Plugins' data, the Configurator's sessions                   |
| `execution`  | Tasks, Runs with their activities, Work Claims, Messages, Artifacts, judgments, outside operations, spending, and the Runner's own schema |
| `knowledge`  | Memory notes and Collections                                                                                                              |

## Commands

Run these from the repository root, `migrate` as the `aidash_owner` login:

```sh
cargo run --locked -p aidash-server --bin manage -- migrate
cargo run --locked -p aidash-server --bin manage -- migrate --plan
cargo run --locked -p aidash-server --bin manage -- showmigrations
(cd server && cargo run --locked --bin manage -- makemigrations --state-source files --dry-run --check)
```

One `migrate` runs at a time, under the advisory lock `71003203`. The `server`
and `worker` commands never migrate. They read the ledger `reinhardt_migrations`
and refuse to start while a migration is pending.

`manage migrate workspaces zero` reverses the whole history, because every other
migration depends on `workspaces/0001_workspace_scope`. Only the empty ledger
stays, and the history can be applied again. A test in `crates/aidash-test-infra`
does both and compares the schemas.

While Aidash has no deployment, edit the migration that creates a table instead of
adding another, and recreate development databases. The ledger holds the names of
migrations and not their text, so nothing refuses a development database that an
older text of this history created.

## Databases it refuses

A new installation can be pointed at an old installation's database by mistake,
even by the old default name `aidash_a`. Two checks stop there and leave the old
database as it was:

1. `verify_clean_or_compatible_database` in `server/src/database/lineage.rs`
   reads the catalog and the ledger in a read-only transaction, before anything
   is migrated, provisioned or served. It accepts an empty database and one whose
   ledger has `workspaces/0001_workspace_scope`. It refuses a database with a
   table that only earlier releases had, with applied migrations of another
   history, or with tables but no migrations. The name of the database plays no
   part, and neither does a table `tenants`, which earlier releases had as well. The
   pools of the server and the Worker and `aidash setup-roles` make the same check
   on their own connections.
2. `workspaces/0001_workspace_scope` raises SQLSTATE `55000` on the same databases,
   for an engine that is run without the server. It is the first statement of the
   history, so nothing is applied before it. The engine may have added its own
   ledger, empty, by then.

## Scope settings

Every transaction carries one scope. `server/src/database/scope.rs` writes it
right after `BEGIN` with `set_config(..., true)`, so it ends with the transaction:

| Setting                 | Value                                                                      |
| ----------------------- | -------------------------------------------------------------------------- |
| `aidash.scope_mode`     | `tenant`, `workspace` or `system`; empty in a transaction on global tables |
| `aidash.tenant_id`      | The Tenant's id in a Tenant or Workspace scope; empty otherwise            |
| `aidash.workspace_id`   | The Workspace's id in a Workspace scope; empty otherwise                   |
| `application_name`      | `<connection name>\|system:<label>` during a scan                          |
| `transaction_read_only` | `on` during a scan                                                         |

- A Tenant scope reaches what the Tenant itself owns: its members, invitations,
  Connections, Registry and Configurator sessions. It reaches no row of a
  Workspace. A Workspace scope reaches the rows of that Workspace and those of the
  Tenant around it.
- The policies take the two ids of a Workspace scope on trust. The statement that
  writes them therefore also looks up the Workspace's Tenant, and the transaction
  is refused if it is another one. An id that names no Workspace passes, because
  that is how one is created.
- A setting that was only ever set locally reads back as the empty string in the
  next transaction of its connection. Empty, missing and malformed all mean "no
  scope", and the policy functions raise SQLSTATE `WS001`.
- A pooled connection is emptied when it opens and each time it is borrowed, and
  reset when it comes back, so no transaction inherits a Tenant or a Workspace.
- The `system` scope is for the closed list of scans in `SystemScan`, which look
  for due work across Tenants and Workspaces and return ids. No request, Agent tool
  or Script uses it. The work itself runs in the scope of the row's Workspace.
- Only `scope.rs` writes the three settings, apart from the functions of the next
  section. A test refuses any other writer.

## Questions that no scope answers

Some questions come before a scope is chosen, and one needs a sum over Workspaces
that the caller may not read. Each has a function, and `scope/lookups.rs` calls it:

| Function                                | Answer                                                  | May be called by                |
| --------------------------------------- | ------------------------------------------------------- | ------------------------------- |
| `aidash_identity_tenants(person)`       | The Tenants a person belongs to                         | server                          |
| `aidash_tenant_workspaces(person)`      | The Workspaces of the scope's Tenant that a person sees | server                          |
| `aidash_invitation_tenant(token_hash)`  | The Tenant that an invitation is for                    | server                          |
| `aidash_workspace_tenant(workspace)`    | The Tenant around a Workspace                           | server, Worker, Preview, Egress |
| `aidash_tenant_month_spend(start, end)` | What counts against the budget of the scope's Tenant    | server, Worker                  |

They are `SECURITY DEFINER`. Each turns the `system` scope on for one query, puts the
caller's scope back and returns only the rows of its argument. Those that depend on
the scope's Tenant raise `WS001` without one. `PUBLIC` may call none of them.
`deploy/postgres/gateway-grants.sql` grants each to the logins above.

`aidash_tenant_month_spend` returns three sums over all Workspaces of the Tenant. Two
are of the model calls that began in the month: what the running ones hold and what the
others cost. The third is `judge_headroom_nanocredits` of every Task that is open now,
whatever the month. It is kept for the Goal judges, so no Workspace can spend what a
sibling's Task needs to be judged. A Workspace counts for no more than is left of its own
monthly budget, because its judges can't spend more either. One without a budget has no
such bound.

It also locks the Tenant's row until the transaction ends. Whoever reserves money after
calling it is counted by the next caller, so two Workspaces can't spend the same rest of
a Tenant's budget.

## Row policies

Every table is `TenantOwned`, `WorkspaceOwned` or `GlobalIdentityOrSystem` in
`server/src/database/classification.rs`. The global ones are `identities`,
`oidc_exchanges`, `credential_store_keys` and the ledger. Each of the others names
its owner in `tenant_id` or `workspace_id` and has the one policy of its tier, forced
on the owner of the tables too:

```sql
CREATE POLICY tenant_isolation ON public.<table> AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));

CREATE POLICY workspace_isolation ON public.<table> AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
```

| `aidash.scope_mode` | `aidash_system_scope()` | `aidash_scope_tenant()` | `aidash_scope_workspace()` |
| ------------------- | ----------------------- | ----------------------- | -------------------------- |
| `workspace`         | false                   | the Tenant's id         | the Workspace's id         |
| `tenant`            | false                   | the Tenant's id         | raises `WS001`             |
| `system`            | true                    | NULL                    | NULL                       |
| anything else       | raises `WS001`          | raises `WS001`          | raises `WS001`             |

The two functions that return an id also raise `WS001` if the setting they read holds
no valid one.

`tenants` and `workspaces` repeat their own `id` as `tenant_id` and `workspace_id`, so
that the same policies fit them.

PostgreSQL evaluates a policy for the rows a statement scans. A statement without a
scope therefore raises as soon as there is a row it could have seen, and finds
nothing in a table that is empty for everyone.

A policy with an `OR` can't narrow an index scan. A query that does more than look up
a row by its `id` therefore names `tenant_id` or `workspace_id` itself, although the
policy already limits what it sees. Without it PostgreSQL reads the other owners' rows
too and drops them: one measured query read 1,025 pages instead of 6.

`server/src/database/policy.rs` renders these statements. The migration that
creates a table also applies its policy, in the same transaction. The assets are
copies of the rendering, and the test
`every_policy_migration_runs_the_rendered_template` compares them. No migration
may write to an owned table, because it has no scope to do so in.

PostgreSQL checks foreign keys without row policies. A reference between two tables of
one tier therefore includes `tenant_id` or `workspace_id`, so a row can't point to
another owner's.

A Workspace-owned table that points to rows of its Tenant, or whose rows the Tenant
pays for, has a `tenant_id` as well:

- `(tenant_id, workspace_id)` references `workspaces`, so the column can only name the
  Tenant around the Workspace. Its default is the scope's Tenant.
- A reference to a row of the Tenant includes `tenant_id` and waits for the commit
  (`DEFERRABLE INITIALLY DEFERRED`). Deleting a Tenant deletes its Registry and its
  Workspaces in an order that PostgreSQL chooses, and both are gone by the commit. A
  row that points to a missing Connection or Script tool is refused there too, not by
  the statement that wrote it.

## What the schema keeps true

- The application chooses every `id`. Times are `timestamptz`, and money is a
  `bigint` of nanocredits.
- A digest is 64 lowercase hex digits, with or without `sha256:` in front: the
  domain writes the prefix for canonical JSON, and stored bytes go without it.
- A Personal Tenant has one member for good, its Owner. Plan connections and external
  Agent profiles belong to that person and exist in no Shared Tenant.
- The person in `tenants.owner_identity_id` is a member of the Tenant with the role
  `owner`. That is checked at the commit, so whoever names another Owner changes both
  rows in one transaction.
- Guard triggers refuse a change that no caller may make, such as a second verdict,
  a renewed expired Work Claim, or a sent operation that becomes unsent without a
  receipt. Each has its rule in its `WHEN` clause and its reason in its argument,
  and reports a violated check under its own name. One of them looks at the caller: a
  login that can't create a Workspace, such as a Worker's, can lock its row and not
  change it.
- A CHECK also passes when it evaluates to NULL. An expression over a nullable
  column has to say what NULL means.
- PostgreSQL uses a GIN index only for operators it can trust ahead of a row
  policy, and the ones for text search and arrays aren't among them. So there is
  none. A search of Memory notes names `workspace_id` itself and reads that
  Workspace's notes through a B-tree index.
- The indexes for scans start with what the scan looks for instead of an owner:
  `task_runs_ready`, `task_runs_leases`,
  `task_help_requests_demand`, `script_calls_running`, `duties_due`,
  `duty_events_due`, `tasks_undelivered_outcomes`, `inference_attempts_unsettled`,
  `uploads_abandoned`, `collections_purge_due` and `collection_records_purge_due`.
- `runner` is the Runner's own schema (ADR 0278). `aidash_runner` reads and writes
  it and nothing in `public`.

## Changing it

The migrations here create the database and are `database_only`. The ORM's view of
the tables goes into a `state_only` migration of the same app, named `*_state`,
which `makemigrations --state-source files` writes from the models.

A new table needs, in one change:

1. a typed `CreateTable`, with `tenant_id` or `workspace_id`, a cascading reference to
   `tenants(id)` or `workspaces(id)`, and the same column in every other reference to
   a table of its tier
2. the policy assets, forward and backward, from `policy::enable` and
   `policy::disable`
3. its line in `server/src/database/classification.rs`
4. its rank in `server/src/database/lock_order/resources.rs`, after the tables it
   refers to
5. an index whose leading columns cover each reference
6. its place in `deploy/postgres/gateway-grants.sql`, if the Preview or Egress gateway
   reads it, or if the Worker must not

Use `RunSQL` only for what Reinhardt has no operation for: functions, triggers, row
policies and other schemas. Say so in a comment, keep the SQL in `sql/forward/`
and `sql/backward/`, and load it with `include_str!`. Migration files are parsed,
not compiled, so they hold literals only.
