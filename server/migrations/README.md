# Aidash migration history

This history creates the database of the Workspace architecture (ADR 0281). It
starts from an empty PostgreSQL 17 database and needs no extension. It neither
adopts nor converts a database of an earlier release: those had another schema
under another history, which remains in Git before this directory was replaced.

| App          | What it creates                                                                                                     |
| ------------ | ------------------------------------------------------------------------------------------------------------------- |
| `workspaces` | The scope functions, Workspaces with members and invitations, files, Duties                                         |
| `identity`   | People and sign-in, the credential store, Connections                                                               |
| `registry`   | Models, Skills and Script tools, Agents and Plugins                                                                 |
| `execution`  | Tasks, Runs, Work Claims, Messages, Artifacts, judgments, outside operations, spending, and the Runner's own schema |
| `knowledge`  | Memory notes and Collections                                                                                        |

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
stays, and the history can be applied again. While Aidash has no deployment, edit
the migration that creates a table instead of adding another, and recreate
development databases.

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
   part. The pools of the server and the Worker and `aidash setup-roles` make the
   same check on their own connections.
2. `workspaces/0001_workspace_scope` raises SQLSTATE `55000` on the same databases,
   for an engine that is run without the server. It is the first statement of the
   history, so nothing is applied before it. The engine may have added its own
   ledger, empty, by then.

## Scope settings

Every transaction carries one scope. `server/src/database/scope.rs` writes it
right after `BEGIN` with `set_config(..., true)`, so it ends with the transaction:

| Setting                 | Value                                                            |
| ----------------------- | ---------------------------------------------------------------- |
| `aidash.scope_mode`     | `workspace` or `system`; empty in a transaction on global tables |
| `aidash.workspace_id`   | The Workspace's id in a Workspace scope; empty otherwise         |
| `application_name`      | `<connection name>\|system:<label>` during a scan                |
| `transaction_read_only` | `on` during a scan                                               |

- A setting that was only ever set locally reads back as the empty string in the
  next transaction of its connection. Empty, missing and malformed all mean "no
  scope", and the policy functions raise SQLSTATE `WS001`.
- A pooled connection is emptied when it opens and each time it is borrowed, and
  reset when it comes back, so no transaction inherits a Workspace.
- The `system` scope is for the closed list of scans in `SystemScan`, which look
  for due work across Workspaces and return ids. No request, Agent tool or Script
  uses it. The work itself runs in the scope of the row's Workspace.
- Only `scope.rs` writes the two settings, apart from the functions of
  `workspaces/0003_workspace_lookups`. Those answer the two questions that come
  before a Workspace is chosen: which Workspaces a person belongs to, and which
  one an invitation opens. A test refuses any other writer.

## Row policies

Every table is either `WorkspaceOwned` or `GlobalIdentityOrSystem` in
`server/src/database/classification.rs`. The global ones are `identities`,
`oidc_exchanges`, `credential_store_keys` and the ledger. Each of the others has
`workspace_id` and one policy, forced on the owner too:

```sql
CREATE POLICY workspace_isolation ON public.<table> AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
```

| `aidash.scope_mode`          | `aidash_system_scope()` | `aidash_scope_workspace()` |
| ---------------------------- | ----------------------- | -------------------------- |
| `workspace`, with a valid id | false                   | the id                     |
| `workspace`, without one     | false                   | raises `WS001`             |
| `system`                     | true                    | NULL                       |
| anything else                | raises `WS001`          | raises `WS001`             |

PostgreSQL evaluates a policy for the rows a statement scans. A statement without a
scope therefore raises as soon as there is a row it could have seen, and finds
nothing in a table that is empty for everyone.

A policy with an `OR` can't narrow an index scan. A query that does more than look up
a row by its `id` therefore names `workspace_id` itself, although the policy already
limits what it sees. Without it PostgreSQL reads the other Workspaces' rows too and
drops them: one measured query read 1,025 pages instead of 6.

`server/src/database/policy.rs` renders these statements. The migration that
creates a table also applies its policy, in the same transaction. The assets are
copies of the rendering, and the test
`every_policy_migration_runs_the_rendered_template` compares them. No migration
may write to a Workspace-owned table, because it has no scope to do so in.

PostgreSQL checks foreign keys without row policies. A reference between two
owned tables therefore includes `workspace_id`, so a row can't point into another
Workspace.

## What the schema keeps true

- The application chooses every `id`. Times are `timestamptz`, and money is a
  `bigint` of nanocredits.
- A digest is 64 lowercase hex digits, with or without `sha256:` in front: the
  domain writes the prefix for canonical JSON, and stored bytes go without it.
- Guard triggers refuse a change that no caller may make, such as a second verdict,
  a renewed expired Work Claim, or a sent operation that becomes unsent without a
  receipt. Each has its rule in its `WHEN` clause and its reason in its argument,
  and reports a violated check under its own name.
- A CHECK also passes when it evaluates to NULL. An expression over a nullable
  column has to say what NULL means.
- PostgreSQL uses a GIN index only for operators it can trust ahead of a row
  policy, and the ones for text search and arrays aren't among them. So there is
  none. A search of Memory notes names `workspace_id` itself and reads that
  Workspace's notes through a B-tree index.
- The indexes for scans start with what the scan looks for instead of
  `workspace_id`: `task_runs_ready`, `task_runs_leases`,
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

1. a typed `CreateTable`, with `workspace_id`, a cascading reference to
   `workspaces(id)`, and `workspace_id` in every other reference to an owned table
2. the policy assets, forward and backward, from `policy::enable` and
   `policy::disable`
3. its line in `server/src/database/classification.rs`
4. its rank in `server/src/database/lock_order/resources.rs`, after the tables it
   refers to
5. an index whose leading columns cover each reference

Use `RunSQL` only for what Reinhardt has no operation for: functions, triggers, row
policies and other schemas. Say so in a comment, keep the SQL in `sql/forward/`
and `sql/backward/`, and load it with `include_str!`. Migration files are parsed,
not compiled, so they hold literals only.
