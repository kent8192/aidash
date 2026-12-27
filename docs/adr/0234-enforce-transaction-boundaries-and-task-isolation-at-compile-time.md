---
status: accepted
---

# Enforce transaction boundaries and task isolation at compile time

Give each task one capability to start a transaction or make an external call.
Borrow it exclusively until the operation finishes. Run independent work in
separate tasks and wait for their cleanup before taking authority again.

## Context

The [OCR rig](https://github.com/kent8192/aidash/issues/1819) exposed three
ways to keep a transaction open across another operation.

- In #1928, maintenance loops polled by `try_join!` or `join!` opened
  independent transactions on the same task.
- In #1967, the worker polled keepalive, authority recheck and progress
  writes alongside inference with `select!` or `join!`. A lease renewal
  could still hold a transaction when inference resumed. Both futures had
  the same `tokio::task::Id`, so `provider_io::require_no_transaction` panicked.
- In #1992, `WorkerAuthority::conduct` dropped the `RwLockWriteGuard` and
  kept `access.tx` open. `dispatch_pending_for_thread` reached
  `run_item_goal_judge` with the database locks still held.

This decision supplements and enforces the Runner boundary in
[ADR 0219](0219-the-server-never-calls-the-runner-while-a-database-transaction-is-open.md),
local ownership and publication at commit in
[ADR 0220](0220-local-transactions-have-one-owner-and-publish-events-at-commit.md)
and the model and embedding boundary in
[ADR 0224](0224-the-server-never-calls-a-model-or-embedding-provider-while-a-database-transaction-is-open.md).

## One exclusive borrow per operation

Define `OutsideTx`, `spawn_isolated` and `TaskGroup` in `aidash-application`.
Domain, application and harness code need no dependency on runtime,
integrations or server. Only a task execution root owns an `OutsideTx`.
It lends `&mut OutsideTx` to a closure. No general constructor returns an
owned token. Its fields are private. It is `Send` so Tokio can move the
task between threads. It is neither `Sync`, `Clone`, `Copy` nor `Default`.
Never put it in an `Arc<Mutex<...>>`.

Require the same `&mut OutsideTx` at both ends of the boundary.

- `Access::scoped`, `Pool::scoped`, `Pool::atomic`, `Pool::atomic_write` and
  `Pool::in_scope` hold the borrow through transaction disposal. The scope
  from `Pool::in_scope` is neither `Clone` nor `Copy`.
- Carry the borrow through `ModelProvider::{infer, infer_attempt}`,
  `EmbeddingProvider::embed`, `PendingEmbedding::embed`, calls on
  `MemoryModels`, `DecisionProvider` and
  `PreparedDispatch::{dispatch, dispatch_reported}`, and credential
  resolution through `ProviderAccess`.
- Require it for sends through `RunnerTransport`, `ExecutionPodRuntime`
  and direct HTTP sends in `aidash-broker`. For `RunnerHttp::snapshot_stream`,
  keep the borrow through response consumption or drop. Returning headers
  cannot free the caller to open a transaction while reading the body.
- Carry it through `ExecutionTool::{invoke, admit, dispatch, mcp_round}`
  and native `Tool::invoke` to the actual dispatch.

Planning, validation and factories such as `SandboxModels::provider` need
no token. Storing an `EmbeddingDispatch` receipt uses the transaction
already lent to the writer.

### What the compiler proves

| Invariant                                                                            | Enforcement                                                                                                                                                          |
| ------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| A transaction closure cannot call an external dispatch API on its token.             | The scope holds the exclusive borrow and lends only transactional access to the closure.                                                                             |
| A second transaction cannot nest on the same token.                                  | Its entry point needs a second mutable borrow.                                                                                                                       |
| Two futures borrowing the same token cannot be polled together on one task.          | Constructing both live borrows fails even for two external calls.                                                                                                    |
| Only approved roots issue tokens, once per task, and each token stays with its task. | Check issuance sites statically and assert task identity and duplicate issuance at runtime. Rust allows a `Send` value to cross tasks.                               |
| Raw spawns and database APIs without tokens cannot bypass the scope.                 | Restrict spawn and owner sites statically and count held transactions at the common backend.                                                                         |
| Every response body stays inside the borrow.                                         | Check stream adapters and test delayed consumption and cancellation. Rust checks a lifetime encoded in a stream type but cannot detect an adapter that detaches I/O. |

### Which functions open a transaction

No public function opens a transaction without the token. A function that
opens one for its caller takes `Opening`, which exists only while the token is
lent, or returns `Open<'o, _>`, which keeps the token until the transaction
ends. `Opening` carries no lifetime, because a future that carries one is not
`Send` ([rust-lang/rust#100013](https://github.com/rust-lang/rust/issues/100013)).
The compiler therefore does not refuse code that stores or returns it; review
does.

A port that opens a transaction for the application either returns a scope
with the token's lifetime, or the use case wraps it in `Held<'o, _>` at once.
`Held::into_unheld` and `Open::detach` give the token back while the
transaction is still open; `task-isolation` lists every caller.

The owners that open beside a transaction their task already holds have names
of their own (`begin_audit`, `begin_under_lease`, `begin_in_cell`, `beside`)
and are listed in `scripts/task_isolation_allowlist.json`. Test fixtures open
without a token only in debug builds, and `fixture-openers` keeps production
code off them.

The token covers transactions, providers, Runners, tools and calls to other
Nodes. It does not cover object storage; `held-blob-io` lists the reads and
writes that still run under a transaction (#2267).

## Finish the transaction before calling out

Keep a non-optional `Transaction` in `Access`. Its policy and credential
row locks and cached decisions belong to exactly that physical transaction.
Remove externally observable `Access::suspend()`, public `Access::begin*`
and unrestricted public `Pool::begin*`. Give `WorkerAuthority` and
`knowledge::Lease` long-lived handles without a transaction. Acquire fresh
access for each phase and eliminate the `Released` and `Away` panic states.

`Access::scoped` owns commit or rollback. Drop the physical transaction
before running any post-commit hook, including `queue_starts.after_commit()`.
Run hooks only after confirmed commit. Cancellation poisons an unfinished
borrow so its owner cannot commit partial work. Roll back failed work and
preserve the failure audit even if the business transaction is poisoned.
If the commit reply is lost, reconcile with the writer using the original
identity and receipt. A missing receipt alone cannot prove rollback. Never repeat an
external effect on the strength of a database retry.

No middleware holds an authority lease around a handler. The transaction that
writes a change made by a Deployment Administrator locks and checks the grant
first, so a grant that ended during the request refuses the write. A change
that another service makes, such as restoring an identity in the common
authentication service, is recorded in such a transaction before the call and
confirmed in a second one after it. One that is not confirmed is withdrawn,
from the record if the request itself cannot.

Run the `MemoryScope` Read → Call → Write sequence from outside both
transactions. Read and commit the inputs, call the provider, then open a
fresh scope to recheck authority, sources and claim before publishing.
A lost claim publishes nothing. Reuse recorded operations on replay.
This replaces reliance on a default no-op `leave()` or on
`Lease::Inherited` suspending its caller's `Access`.

## Protocols that need an owner

None of these protocols may issue a generic `OutsideTx` or authorize a
generic provider or Runner call. For each additional connection, reserve
capacity and ensure the child cannot wait for a lock that only its waiting
parent can release.

- **BorrowedAccess** temporarily lends the same physical transaction.
  The original owner retains commit, poisoning and audit responsibility.
  Cancellation of the loan poisons that owner.
- **Independent Audit** writes durable refusal evidence on its own
  connection under ADR 0220. Release it after that write even when the
  business change rolls back. An authority whose answer is used only after its
  transaction ended needs no such connection: its audit commits with that
  transaction, or alone once a rollback has ended it. Only an authority that is
  kept through an effect has to write its audit beside itself.
- **Under-lease** permits bounded database work under a protected parent.
  Finish or roll back the inner work and release its connection before
  returning to the parent. Work that must commit by itself, such as a Pod's
  Egress credential, uses the control pool, so parents that fill the work pool
  never wait for each other.
- **Tool Batch** keeps [one authority lease](0010-tool-batches-share-one-authority-lease.md).
  Check and admit every call before dispatch. Budget the inner transactions
  at step admission and retain the shared locks until the slowest call and
  its cleanup finish. The step lends the lease to the calls: that lets them
  start while it is open, and excuses no other transaction. The disposal hold
  of each inner transaction keeps the lease, so the step cannot end it before
  the last physical rollback, and a cancelled step leaves it to that rollback.
  Only a step that calls tools, or takes up a call that waited for its
  operation, keeps this lease. Every other step, the one that ends the Run with
  an answer included, commits its admission and works in phases, each with the
  full recheck. A call that has to read stored bytes, embed a query or have a Pod
  placed gives the lease up for it and takes it back with that recheck. A call
  that is itself a request to a service or the Runner releases the transaction
  lease once admitted ([ADR 0010](0010-tool-batches-share-one-authority-lease.md)
  lists them) and holds a shared session-level advisory lock on an idle sentinel
  connection outside the application pools until the lease is retaken, so an
  [Authority Change](0121-an-authority-change-raises-a-flag-and-new-work-checks-it-at-its-entrance.md)
  waits for the call (or refuses with `Policy Busy` on timeout) without any
  database transaction staying open across external I/O. Unsent calls freeze
  behind a raised Authority Change flag before sending. Runner file writes and
  copies in a Subnode Thread likewise hold a shared Subnode session lock until
  settlement commits, so Subnode end waits for them without an open transaction.
- **External Agent artifacts** use the same sentinel for a nonblocking,
  exclusive session lock per job. A reconciler acquires it before rechecking
  the Operation, keeps it across the whole file transfer and releases it after
  settlement. The sentinel also rejects a second local writer because session
  locks are reentrant. Other jobs can proceed while the owner waits on Runner
  I/O. If settlement fails, a later sweep can replay the transfer.
- **Cross-Cell** gives `cells.rs` and `credential_cells.rs` one coordinator.
  Specify the participating Cells and lock order before acquisition,
  budget all connections together and release them on success, failure
  and cancellation. Preserve coordinated commit and recovery across Nodes.
  One plan names home, the Directory and every owner of an operation. It
  reserves one connection per Cell from each process pool, takes the pools in
  one order, and opens every transaction before the operation takes its first
  lock. So an operation never waits for a connection while it holds a lock, and
  two operations never each hold a part of what the other needs. A Cell takes
  part once: a Directory that owns Nodes, or an owner that also keeps the
  credential in use, shares one transaction. The owners commit by name, then
  the Directory, then home. The operation reads the policy once without a lock
  to name the Cells, and refuses when the locked policy names another. Work
  outside this coordinator that needs a second Cell while it holds a
  transaction never waits for that connection: it gets one at once or fails
  with a retry.

Two companion protocols must land before sealing the database APIs.

- In `drives/jobs.rs`, commit a durable staging reservation before upload.
  Verify ownership before finalization. Let `jobs/ownership.rs` identify
  the owner and `jobs/reconcile.rs` recover interrupted uploads.
- In `plan_connections.rs`, serialize OIDC refresh durably across all
  workers and service instances per
  [Plan Connection](0007-plan-connections-belong-to-one-subject.md), never
  with an in-process lock alone. Two competing instances elect exactly one
  refresh owner via a durable database claim carrying a monotonic fencing
  generation, commit that claim before the network call, and fence the
  rotated credential write on that exact owner and generation. Isolate
  `secret_store.rs` reads and writes, including the self-hosted
  [PostgreSQL Secret Store](0170-self-hosted-plan-connections-use-the-postgresql-secret-store.md),
  so no database transaction spans the OIDC HTTP call. If ownership expires
  or a worker crashes after provider dispatch with an unknown outcome
  (provider succeeded before rotated credential storage completed), an
  expired claim must never silently authorize a second refresh: mark the
  refresh outcome uncertain/reconciliation-required and reconcile or require
  explicit recovery rather than re-sending a rotating refresh token.

A write to the Secret Store happens with no transaction open, so its owner's
claim can expire before the call arrives. The Store itself therefore refuses a
late call. A resource lives once: deleting it retires its name, and every later
create or write of that name fails. A cleanup that destroys versions one by one
deletes the resource only while it is empty, so it cannot remove what a newer
owner of the same record wrote. PostgreSQL decides both under the resource's
row lock. For a Store outside the database, `retired_secret_names` records the
name before the deletion. Later writes of it are refused, and a sweep deletes
again what a write sent before the deletion left there. The record names no
Tenant and is kept after the Tenant's purge; the pause between its sweeps
doubles each time. A name whose deletion failed waits ten minutes, so failing
names do not hold up the others.

Limit work on a token with `OutsideTx::deadline`, never with a plain timeout.
A deadline ends external I/O at once, but it waits for a transaction the task
holds, also one that a credential source or Secret Store opened by itself
inside an exchange. The database adapter reports each transaction from `BEGIN`
until it ended, so no caller has to remember this.

The sole ADR 0224 exception is the Drive personal index (#1908). Keep the
requester's policy lease for consent protection and mark exactly one send
with a single-use exception token. It cannot create an `OutsideTx` or
cover another send. Remove the marker when #1908 is resolved.

## Isolate tasks and join them before recovery

Normal `spawn_isolated` requires `&mut OutsideTx` at spawn. Otherwise a
transaction could start a provider-calling child and wait for it while
holding a lock the child needs. The child runs under its own task root.
Use a `JoinSet` in `TaskGroup`. Collect every Tool Batch and Decision Judge
outcome. On a maintenance failure cancel the remaining siblings immediately.

When a race ends normally, call `abort()` on losing children and then join
them all. Only then may recovery or authority acquisition begin. An abort
request can return while a child still owns its transaction. Abort on drop
alone cannot await child disposal when the parent itself is cancelled;
therefore every task group or isolated child that may hold database locks or
authority must register with a surviving cleanup owner (the enclosing
process/step supervisor drain barrier, paired with a durable lease/generation
fence). When a parent is cancelled, that surviving owner aborts the child
tasks, awaits completion of their rollback/disposal (including retaining the
parent Tool Batch shared lease and blocking authority withdrawal or
next-generation lease recovery per ADR 0010 / ADR 0121 until every admitted
child's cleanup finishes), and only then releases the barrier or advances
recovery. A child that registers with a supervisor of its own holds its
caller's owner as well, including the owner of a worker step that runs on
its caller's task, so a dropped step cannot leave that child unobserved.
After sibling cleanup propagate a child panic with
`resume_unwind`.

Independent maintenance and keepalive tasks establish their own visibility.
Tool Batch, Decision and Cell children carry the parent's expected
[Visibility Epoch](0153-visibility-is-checked-per-transaction-and-a-step-waits-for-its-connections-before-it-starts.md).
Install a task-local check from that value in each child. Check every
transaction and report staleness to the parent even if a child handles the
error locally. Refuse an autocommit row stream there: it has no transaction to
check. Refuse stale adoption and resume from fresh state.

Set task locals per item, including when completion order differs from
call order.

- Inherit `tracing::Span::current()`. Start a fresh `refusal_note` and
  return it with the outcome. The parent merges notes in call order.
- Each protocol specifies the child's `fair_share` budget, `labels` and
  `distribution` context. Establish `ownership` for that work, select
  `auxiliary` status explicitly and decide where child `timings` accrue.
  Leave unrelated context unset.
- Never inherit `KNOWN_EXCEPTION` or ownership relaxations.

## Enforcement and acceptance

Run `scripts/static_checks.py` in the existing CI `scope` job within its
three-minute budget. Scan production code in `server/src`,
`crates/{aidash-application,aidash-harness,aidash-runtime,aidash-integrations}/src`
and `enterprise/**/src`.

- Reject bare `tokio::{select!, join!, try_join!}`,
  `futures_util::future::{join_all, try_join_all, select_all}`,
  `future::{join, try_join, select}`, `FuturesUnordered`, `FuturesOrdered`,
  `buffered`, `buffer_unordered`, `for_each_concurrent` and
  `try_for_each_concurrent`.
- Restrict raw `tokio::spawn`, `JoinSet::spawn`, `Handle::spawn`,
  `OutsideTx` issuance and transaction-owner construction to approved sites.
  Validate each `// allow-same-task-mux: <reason>` against the allowed
  target and operation kind. Reject empty justifications, mismatches and
  stale allowlist entries. A comment alone cannot approve a new root.

Keep debug `provider_io::require_no_transaction` and unify `Held` tracking
at the common database backend. Assert task affinity and single issuance
and retain second-transaction detection (#1853).

Compile-fail tests must reject all three conflicting borrows in the table
and a normal spawn inside a transaction. Exercise a real database through
read, dispatch and write. Verify lock release before dispatch, cancellation
poisoning, durable refusal evidence, uncertain commit reconciliation,
withdrawal during a batch, stale child rejection, cleanup before retry, and
a cancelled parent with a deliberately delayed child rollback proving that
recovery and authority withdrawal cannot overtake the admitted child's
cleanup. For the Plan Connection refresh companion, verify competing workers
and crash/interruption between provider success and rotated-credential
storage against the self-hosted PostgreSQL Secret Store using a fixture
provider (no live credentials), confirming fenced storage writes and no
silent second refresh on an expired uncertain claim. Run the #1819 OCR rig
with maintenance active, inference spanning lease renewal and a real Goal
Judge. Require completed work, continuing renewals and no
second-transaction warnings, boundary panics or stalled recovery.

## Rejected alternatives

- Stripping `tx` out of `Access` lets a cached authorization outlive the
  row locks that justified it.
- A shared `&OutsideTx` for I/O permits two dispatch futures to overlap
  on one task and also conflicts with sending shared references to a
  non-`Sync` token across threads.
- `unsafe fn OutsideTx::assume_outside_tx()` would let each caller assert
  a task invariant it cannot establish. A policy error needs no Rust
  memory unsafety to occur.
- Removing the Tool Batch lease now would let withdrawal commit between
  admission and adoption. First enforce grant generations at adoption
  and define what happens to completed reads after withdrawal.

## Rollout

[Issue #2015](https://github.com/kent8192/aidash/issues/2015) tracks the
stack. Integrate #1818, #1855, #1910, #1931, #1983 and #1995 into
`develop/0.1.0` before relying on their fixes.

1. Record this decision.
2. Introduce `OutsideTx`, scoped and atomic database APIs, issuance checks,
   compile-fail coverage and one database → provider → database path.
3. Introduce `TaskGroup` and `spawn_isolated`, isolate workers and
   maintenance (#1928, #1967), join cancelled children and expand static checks.
4. Migrate `WorkerAuthority` and the Conductor. Verify #1992 through the
   real Goal Judge.
5. Migrate provider, Memory and Semantic sends and the outer Read → Call → Write sequence.
6. Migrate Tool Batch and Decision calls with withdrawal protection,
   Visibility Epoch checks and ordered adoption.
7. Implement Cross-Cell coordination and migrate remaining concurrent
   streams in runtime, application and server. Land the separate Drive
   staging and Plan Connection refresh companion PRs before PR 8.
8. Seal remaining unrestricted database entry points, finalize the
   allowlist and run the full compile-fail, real-database and OCR suites.

Admission and wakeup primitives belong to #2033. The `enterprise/auth`
transaction and refresh-family lock protocol belongs to #2034.
