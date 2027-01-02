---
status: accepted
---

# Database locks follow a typed repository-wide hierarchy

Decided on 2026-12-20 in the #2016 grilling and revised after advisor review. Builds on [ADR 0220](0220-local-transactions-have-one-owner-and-publish-events-at-commit.md), [ADR 0222](deprecated/0222-a-card-s-team-state-has-one-writer.md), [ADR 0226](0226-aggregate-state-machines-own-transitions-and-runtimes-only-observe.md), [ADR 0227](deprecated/0227-run-execution-state-machine-interventions-and-card-progress-ownership.md) (invariants I-1..I-7) and ADR 0224 (#1823).

During live verification of the OCR rig (#1819), `memory_engine_jobs` `Claimed::read()` acquired `memory_banks` (`FOR SHARE` via `public.aidash_lock_bank`) before `threads` (`FOR SHARE`), inverting the `threads -> memory_banks` lock order used by concurrent writers (`Claimed::write()` locking `threads` before `bump_bank` updated `memory_banks`) and triggering PostgreSQL `40P01` deadlocks (#1932). Even after the point fix in PR #1935, roughly 484 production row-lock sites and 33 `public.aidash_lock_*` SQL gateway lock functions remained ordered only by convention, and the advisor audit uncovered additional concrete inversions in `remote_memory.rs` (`memory_participants -> threads` vs `upgrade_participant`), `engine_jobs.rs` (`memory_engine_jobs -> memory_bank_settings`), `settle.rs` (`settle_requests -> Thread/Task/Run`), and `semantic.rs` (`semantic_entries -> Thread/index`).

## Decisions

### 1. One explicit, empirically audited resource-order DAG (no ad-hoc alphabetical ties)

Every blocking row lock (`FOR KEY SHARE`, `FOR SHARE`, `FOR NO KEY UPDATE`, `FOR UPDATE`, `public.aidash_lock_*`), transaction-scoped advisory lock, and core-table mutating DML in `server` follows a **single explicit resource-order DAG** derived by statically extracting all waitable lock edges from the codebase in PR 1, resolving every cycle first, and assigning each table and logical advisory-lock resource an explicit rank (never relying on incidental alphabetical table names within a tier).

The canonical DAG must satisfy all verified architectural edges from the existing codebase and ADRs:

1. **Authority & Purge boundaries**: `authorization_bundles` (`policy`) and `tenants` / `nodes` precede `node_deletions` / `tenant_deletions` (matching `node_purge.rs`'s `AuthorizationBundle::lock_snapshot -> lock_tenant -> hold` order).
2. **Card Writer & Team boundaries (aligning ADR 0222 and ADR 0227 I-3)**:
   - `card_heads` precedes `threads`, `tasks`, `task_executions` (Run), and `subnodes`.
   - Several heads are locked in key order, and the key of a Card's own head comes before the keys of its teams' heads (`CardHead::order_keys`). A transaction that needs both locks them in one call.
   - Card Writer discovers pending work via **unlocked reads** under `card_heads`, acquires required business rows in canonical order (`threads -> tasks -> task_executions -> subnodes`), and only then locks and re-verifies the request row (`settle_requests`, `card_effects`, `card_intervention_requests`, `card_judge_requests`). This removes the existing `settle.rs` conflict (`settle_requests -> finalization::task`) and unifies Settle, Stop Effects, Interventions and Judge requests under ADR 0227 I-3.
3. **Task, Run and Subnode order**:
   - `tasks` precedes `task_executions` (Run).
   - `task_executions` (Creator Run) precedes `subnodes` (matching `identity/repositories/subnodes.rs::lock_pair()` and `execution/repositories/subnodes.rs::lock_for_end()`). Any reverse path uses `NOWAIT` or ADR 0220's rollback-and-reacquire protocol rather than waiting while holding `subnodes`.
4. **Knowledge / Memory order**:
   - `threads` precedes `memory_bank_settings`, `memory_banks`, `memory_participants`, `memory_run_bindings`, and `semantic_entries`, which precede `memory_units`, `memory_publications`, `memory_journal_proofs`, `memory_run_reads`, and `memory_engine_jobs`.
   - `remote_memory.rs` establishes authority, discovers the Thread set, acquires locks in `threads -> memory_participants` order, and re-validates bindings so cached remote searches cannot deadlock with `upgrade_participant()`.
   - `engine_jobs.rs` (`Claimed::write`) acquires `threads -> memory_bank_settings` before locking `memory_engine_jobs` (or re-acquires in canonical order on contention).
5. **Duty & Authorization Thread order**:
   - `authorization_threads` and `duties` receive explicit relative ordering in PR 1 so `duties.rs` takeover never inverts `authorization_threads` updates against readers.
   - Work that stages blobs (ADR 0255) locks the Card, then the digests in digest order, then the Scratch Space, the Task Layer and its command. A digest found later is asked for without waiting (item 8). The deletion fence comes before the upload reservations of the same digests.
   - A row that a worker claims for itself has a rank of its own when it is locked at another point than the same table's other rows. The claim of the Materialization worker (`MaterializeClaims`) follows the Layer's checkpoints, while the outbox locks its commands before them.
6. **Separated Event FK protection vs Event publication sequence leaf**:
   - `public.aidash_lock_event_keys` actually acquires `tenants`, `node_names`, and `threads` (`FOR KEY SHARE NOWAIT`), not the event sequence. Each key obeys its actual target table's rank (and `NOWAIT` discipline).
   - Statement trigger checks on `atomic_gate` (`FOR SHARE NOWAIT`) are modeled explicitly as a late non-blocking (`NOWAIT`) guard rather than a blocking tier.
   - Only the **shared event publication sequence advisory lock** (`event_records/publication.rs`) sits at the commit-end leaf (ADR 0220, ADR 0227 I-6), immediately after `run_inbox_heads` (ADR 0227 I-5).
7. **Same-table multi-row locking**:
   - Multi-row locks require a sorted key collection (`SortedIds<T>`) AND a query shape that guarantees PostgreSQL acquires locks in that deterministic order (e.g., ordered `SELECT ... ORDER BY id FOR ...` or ordered `unnest(...) WITH ORDINALITY` join—never an unordered `WHERE id IN (...)` alone).
8. **ADR 0220 discover-later escape hatch**:
   - Acquiring an earlier (lower-rank) resource discovered after a later (higher-rank) lock is permitted only via an explicit `try_escalate_nowait` helper (`NOWAIT` / `SKIP LOCKED` non-waiting); on refusal (`55P03`), the transaction owner rolls back and re-acquires the known set in canonical order.
   - Note: Cross-connection wait cycles (as in ADR 0220) remain governed by ADR 0220's single-owner and explicit inner-transaction rules; transaction-local tracking cannot observe another connection's locks.

### 2. Two-layer enforcement: compile-time proofs plus physical-executor rank tracking

Introduce `server/src/database/lock_order.rs` using a two-layer design that preserves existing `native::Transaction`, `Access`, `knowledge::Lease`, `lend()/restore()`, `into_executor()` and `dyn TransactionExecutor` boundaries:

1. **Borrowed compile-time lock scope (`LockedTx<'tx, R>`) and entity proof guards (`LockProof<'tx, Entity, Mode>`)**:
   - Callers enter a typed lock scope via `tx.lock_scope()`. Each lock helper advances the scope's type-level rank monotonically (`R <= TargetRank`).
   - Parent-child lock boundaries require a `LockProof<'tx, Entity, Mode>` bound to **both** the owning transaction identity and the locked entity identity, distinguishing all four PostgreSQL row-lock modes (`KeyShare`, `Share`, `NoKeyUpdate`, `Update`) with explicit strength subsumption.
   - `SKIP LOCKED` and optional lookups issue a `LockProof` only for rows actually locked and returned.
2. **Physical-executor rank tracker inside `poison::Remembering`**:
   - Store the runtime lock tracker inside `poison::Remembering` (or an inseparable sibling inside the physical transaction executor), NOT on the outer `native::Transaction` wrapper. This guarantees the tracker moves atomically across `lend()` / `restore()` and remains active after `into_executor()` type erasure.
   - **Savepoint semantics**: Savepoint creation snapshots tracker state; `ROLLBACK TO SAVEPOINT` restores prior rank/mode history and invalidates proofs acquired inside the rolled-back savepoint (matching PostgreSQL releasing those locks); `RELEASE SAVEPOINT` merges child history into the parent.
   - **Same-row re-acquisition**: Re-locking an already-held `(resource, id)` at an equal or weaker mode is permitted; implicit lock-strength upgrades (e.g., `Share -> Update`) on an already-locked row are rejected to prevent upgrade deadlocks.
   - **Fail-closed on violation**: Any runtime rank violation panics in debug/test builds and **poisons the transaction as rollback-only** via `poison::Remembering` before returning `Error::LockOrderViolation` (plus a telemetry counter) in production, so callers cannot swallow the error and commit.

3. **Erased executors ask the runtime tracker instead of carrying a proof** (amended 2026-12-23, #2016 review):
   - Code that receives only `dyn TransactionExecutor` cannot name a `LockProof` in its signature: the proof borrows the `LockedTx` it came from. Requiring one there would change ORM and framework boundaries that this section keeps. A `CardHead` lock behind such a boundary is therefore proved at run time.
   - The helper first asks the tracker behind the executor, before it sends any lock statement. An executor that no tracker watches is refused with `Error::LockOrderViolation`, so an unproven lock is never taken.
   - The tracker knows which rows this physical transaction holds, in which mode and up to which savepoint, so the answer is as exact as a proof. It comes at run time, though: code that holds the concrete `native::Transaction` keeps using `LockProof`.

### 3. Guarded implicit-lock DML, UPSERTs, advisory locks and static checks

Because real deadlocks arise from implicit row locks as well as `SELECT ... FOR ...` (`bump_bank` uses `UPDATE`, while `CardHead::lock()` and `RunInbox::lock()` use `INSERT ... ON CONFLICT DO UPDATE`):

- Mutating DML (`UPDATE`, `DELETE`, `INSERT ... ON CONFLICT DO UPDATE`, ORM locking helpers, and registered advisory locks) on core contended tables (`card_heads`, `subnodes`, `threads`, `tasks`, `task_executions`, `memory_banks`, `memory_bank_settings`, `memory_participants`, `memory_units`, `run_inbox_heads`) must route through `lock_order`-integrated helpers that register rank/mode (or require a matching `LockProof`).
- Advisory locks register both their logical resource rank and key namespace in `lock_order.rs`.
- Extend `scripts/static_checks.py` (within the 3-minute CI `scope` job) to forbid raw `LockType::*`, raw `FOR UPDATE`/`FOR NO KEY UPDATE`/`FOR SHARE`/`FOR KEY SHARE`, raw `public.aidash_lock_*`, raw `pg_advisory_xact_lock*`, and unguarded core-table mutating DML/UPSERTs outside `lock_order` and authorized lock-repository modules.

### 4. Incremental rollout (PR 1–4 of the #2016 stack)

1. **PR 1**: Run static extraction of waitable lock edges across `server`, finalize the cycle-free explicit resource order, implement `server/src/database/lock_order.rs` (`LockedTx`, `LockProof` with 4 PostgreSQL modes, ordered `SortedIds`, `try_escalate_nowait`, `poison::Remembering`-backed tracker with savepoint rollback/release and rollback-only poisoning) and `scripts/static_checks.py` scaffolding.
2. **PR 2**: Migrate `knowledge` locks (`threads`, `memory_bank_settings`, `memory_banks`, `memory_participants`, `memory_units`, `memory_engine_jobs`, `semantic_entries`, `bump_bank`).
3. **PR 3**: Migrate `execution` / `conductor` locks (Card Writer unlocked discovery + ordered lock acquisition across Settle, Effects, Interventions and Judge; `tasks -> task_executions -> subnodes`; `run_inbox_heads`; event publication sequence leaf).
4. **PR 4**: Migrate remaining subsystems (`identity`, `drives`, `workspaces`, `registry`, `uploads`, `marketplace`) and all remaining `public.aidash_lock_*` and advisory locks, then flip `scripts/static_checks.py` to fail on any unguarded production lock site.

## Considered Options

- **Fixed 8-tier table with alphabetical intra-tier tie-breaking.** Rejected after advisor audit: collided with 8 real codebase lock orders (`Creator Run -> Subnode`, `tasks -> task_executions`, `CardHead -> Settle -> Thread/Task/Run`, `AuthorizationBundle -> node_deletions`, `aidash_lock_event_keys` vs sequence lock).
- **Making `native::Transaction<R>` generic across the entire codebase.** Rejected: `Transaction` crosses `Access`, `knowledge::Lease` (6 variants), `lend()/restore()`, and `dyn TransactionExecutor`; propagating `<R>` across hundreds of async functions worsens compiler peak memory (#1873), breaks object-safe traits, and encourages rank-erasure escape hatches.
- **Tracking runtime rank only on the outer `Transaction` wrapper with a 2-mode `Shared/Exclusive` enum.** Rejected: `lend()/restore()` and `into_executor()` would bypass it, savepoint rollbacks would leave stale proofs valid, and 2 modes cannot model PostgreSQL's 4-mode row-lock compatibility (`KEY SHARE` / `SHARE` / `NO KEY UPDATE` / `UPDATE`).

## Consequences

- Every lock inversion inside a scope or parent-child boundary fails to compile, and cross-helper or type-erased inversions poison the transaction before hitting PostgreSQL.
- Card Writer unifies lock acquisition order across Settle, Stop Effects, Interventions and Judge requests, matching ADR 0227 I-3.
- Adding a new locked query, UPSERT lock, gateway lock function or advisory lock requires registering its explicit DAG position in `lock_order.rs`.
