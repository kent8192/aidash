---
status: accepted
---

# Database locks follow a typed repository-wide hierarchy

Decided on 2026-12-20 in the #2016 grilling. Builds on [ADR 0220](0220-local-transactions-have-one-owner-and-publish-events-at-commit.md), [ADR 0222](0222-a-card-s-team-state-has-one-writer.md), [ADR 0226](0226-aggregate-state-machines-own-transitions-and-runtimes-only-observe.md), [ADR 0227](0227-run-execution-state-machine-interventions-and-card-progress-ownership.md) (invariants I-1..I-7) and ADR 0224 (#1823).

During live verification of the OCR rig (#1819), `memory_engine_jobs` `Claimed::read()` acquired `memory_banks` (`FOR SHARE` via `public.aidash_lock_bank`) before `threads` (`FOR SHARE`), inverting the `threads -> memory_banks` lock order used by concurrent writers (`Claimed::write()` locking `threads` before `bump_bank` updated `memory_banks`) and triggering PostgreSQL `40P01` deadlocks (#1932). Even after the point fix in PR #1935, roughly 484 production row-lock sites and 33 `public.aidash_lock_*` SQL gateway lock functions remained ordered only by convention.

## Decisions

### 1. One canonical 8-tier lock DAG across the repository

Every explicit row lock (`FOR UPDATE`, `FOR NO KEY UPDATE`, `FOR SHARE`, `FOR KEY SHARE`, `public.aidash_lock_*`), advisory transaction lock, and core-table mutating DML in `server` follows a single monotonic tier order:

| Tier | Resources (intra-tier ordered by ascending table name)                                                                                                                                                                                                                                         |
| ---- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| T0   | `atomic_gate`, `tenants`, `nodes`, `node_names`, `node_deletions`, `tenant_deletions`                                                                                                                                                                                                          |
| T1   | `authorization_bundles` (`policy`), `dashboard_identities`, `dashboard_mappings`, `authorization_credentials`, `authorization_peer_mappings`, `authorization_remote_grants`, `authorization_catalog`, `registry`                                                                               |
| T2   | `card_heads`, `subnodes`, `authorization_threads`, `scratch_spaces`, `drives`, `memory_tenant_scope`                                                                                                                                                                                           |
| T3   | `threads` (`lock_thread`, `aidash_lock_source_thread`)                                                                                                                                                                                                                                         |
| T4   | `tasks`, `task_executions` (Run), `core_operations`, `memory_banks`, `memory_bank_settings`, `memory_participants`, `memory_run_bindings`, `drive_versions`, `agent_knowledge_extractions`, `duty_*`                                                                                           |
| T5   | `run_interventions`, `settle_requests`, `card_effects`, `card_judge_requests`, `memory_units`, `memory_publications`, `memory_journal_proofs`, `memory_run_reads`, `memory_engine_jobs`, `drive_entries`, `messages`, `human_requests`, `invocations`, `run_context_events`, `run_activations` |
| T6   | `run_inbox_heads` (leaf lock per ADR 0227 I-5, including recipient FK `KEY SHARE` protection)                                                                                                                                                                                                  |
| T7   | Shared event sequence lock and `aidash_lock_event_keys` (commit-end leaf per ADR 0220 and ADR 0227 I-6)                                                                                                                                                                                        |

- **Same-table multi-row locks**: Locking multiple rows of the same table requires a sorted key slice (`SortedIds<T>`, ascending primary key / UUID order) so two callers never lock `{A, B}` and `{B, A}` in opposite orders.
- **ADR 0220 discover-later escape hatch**: When a transaction discovers an earlier-tier resource after locking a lower-tier one, only an explicit `try_escalate_nowait` helper is permitted; on lock refusal (`55P03`), the owner rolls back and re-acquires the known set in canonical order.

### 2. Two-layer enforcement: compile-time proofs plus lightweight transaction rank tracking

Introduce `server/src/database/lock_order.rs` using a two-layer design that preserves existing `native::Transaction`, `Access`, `knowledge::Lease`, `lend()/restore()` and `dyn TransactionExecutor` boundaries:

1. **Borrowed compile-time lock scope (`LockedTx<'tx, R>`)**:
   - Callers enter a typed lock scope via `tx.lock_scope()` starting at `T0`. Each lock helper advances the scope's type-level rank monotonically (`R <= TargetTier`), making cross-tier inversions inside a scope fail to compile.
2. **Entity-scoped proof guards (`LockProof<'tx, Entity, Mode>`)**:
   - Parent-child lock boundaries require a proof guard carrying both lock strength (`Shared` vs `Exclusive`, where `Exclusive` downgrades to `Shared` automatically) and the locked entity identity.
   - For example, `aidash_lock_bank` requires `&LockProof<'tx, Thread, M>` whose `thread_id` matches `bank.thread`, preventing both `memory_banks -> threads` inversion and `Shared -> Exclusive` upgrade deadlocks.
3. **Transaction-internal rank tracker (`max_lock_tier: u8` + intra-tier history)**:
   - `native::Transaction` (alongside `poison::Remembering`) tracks the highest lock tier and intra-tier `(table, id)` acquired on that transaction so calling `tx.lock_scope()` a second time across helper boundaries cannot silently restart at `T0`.
   - Violations panic immediately in debug/test builds and abort with `Error::LockOrderViolation` plus a telemetry counter before issuing the PostgreSQL lock query in production, ensuring a bug rolls back cleanly rather than hanging in a deadlock cycle.

### 3. Guarded implicit-lock DML and static checks

Because the writer side of #1932 locked `memory_banks` through an implicit `UPDATE` (`bump_bank`) rather than `SELECT ... FOR UPDATE`, row-lock guards alone leave a regression hole:

- Mutating DML (`UPDATE` / `DELETE`) on core contended tables (`card_heads`, `subnodes`, `threads`, `task_executions`, `memory_banks`, `memory_bank_settings`, `memory_units`, `run_inbox_heads`) must go through helpers requiring an `Exclusive` proof (or matching tier lock).
- Extend `scripts/static_checks.py` (within the 3-minute CI `scope` job) to forbid raw `LockType::*`, raw `FOR UPDATE`/`FOR SHARE`, raw `public.aidash_lock_*` invocations and unguarded core-table DML outside `lock_order` and authorized lock-repository modules.

### 4. Incremental rollout (PR 1–4 of the #2016 stack)

1. **PR 1**: `server/src/database/lock_order.rs` (`LockedTx`, `LockProof`, `SortedIds`, `try_escalate_nowait`, transaction-internal rank tracking) and `scripts/static_checks.py` scaffolding.
2. **PR 2**: Migrate `knowledge` locks and `aidash_lock_bank*` / `unit` / `participant` / `bump_bank` (making #1932 impossible to compile).
3. **PR 3**: Migrate `execution` / `conductor` locks enforcing ADR 0227 I-1..I-7 (`card_heads`, `threads`, `task_executions`, `run_interventions`, `run_inbox_heads`, `event_sequence`).
4. **PR 4**: Migrate remaining subsystems (`identity`, `drives`, `workspaces`, `registry`, `uploads`, `marketplace`) and all remaining `public.aidash_lock_*` functions, then flip `scripts/static_checks.py` to fail on any unguarded production lock site.

## Considered Options

- **Making `native::Transaction<R>` generic across the entire codebase.** Rejected: `Transaction` crosses `Access`, `knowledge::Lease` (6 variants), `lend()/restore()`, and `dyn TransactionExecutor`; propagating `<R>` across hundreds of async functions degrades compiler peak memory (#1873), breaks object-safe traits, and encourages rank-erasure escape hatches on conditional lock branches.
- **Scoping proof guards to `knowledge` only.** Rejected: leaves ADR 0227 I-1..I-7 and other multi-table writers unenforced and fragments lock ordering across ad-hoc conventions.
- **Guarding `SELECT ... FOR ...` only without guarding `UPDATE`/`DELETE`.** Rejected: misses implicit row locks like `bump_bank` (`UPDATE memory_banks`), which directly caused #1932.

## Consequences

- AB-BA lock inversions inside a function or across parent-child boundaries become compile errors, and cross-helper inversions are caught immediately before hitting PostgreSQL.
- Migrating all ~484 lock sites in PR 2–4 will mechanically audit every existing multi-table lock edge against the 8-tier DAG and surface any latent deadlock pairs.
- Adding a new locked query or gateway lock function requires placing its table in the canonical DAG rather than inventing local ordering rules.
