---
status: accepted
---

# Activation scans discover candidates read-only and sleep until due

Decided on 2026-12-20 in the #2016 grilling. Builds on [ADR 0152](0152-tenant-work-shares-database-connections-during-a-shortage.md), [ADR 0167](0167-the-activation-stream-holds-one-message-per-unsettled-activation.md), [ADR 0198](0198-cells-of-plain-postgresql.md), [ADR 0220](0220-local-transactions-have-one-owner-and-publish-events-at-commit.md), [ADR 0226](0226-aggregate-state-machines-own-transitions-and-runtimes-only-observe.md) and [ADR 0228](0228-side-effect-approval-outage-and-distributed-protocol-state-machines.md).

During live OCR rig verification (#1819), `activation::lease` / `fair_page()` locked up to 128 candidate `task_executions` rows with `FOR UPDATE SKIP LOCKED`—including `WAITING` Runs whose `wake_at` was an hour away—and held those locks for 144–200 ms per scan while `due()` issued sequential per-row queries (#2001). Workers spun at ~99% CPU and starved Work Queue `lock_for_queue` (`FOR NO KEY UPDATE NOWAIT`) with SQLSTATE `55P03`. Lateral audit also revealed that `placement/candidates.rs::turn()`, invoked from inside `due()`, acquired `FOR NO KEY UPDATE SKIP LOCKED` on older `task_executions` / `core_operations` rows during candidate evaluation, leaking locks even when `fair_page()` itself was unlocked (PR #2007).

## Decisions

### 1. Two-phase transaction split with a `READ ONLY` discovery phase

Separate candidate discovery from lease acquisition across **two independent database transactions**:

1. **Phase 1 — `READ ONLY` candidate discovery**:
   - Opens a PostgreSQL `READ ONLY` transaction (`BEGIN READ ONLY` / `SET TRANSACTION READ ONLY`). Because PostgreSQL rejects `FOR UPDATE` / `FOR NO KEY UPDATE` inside a read-only transaction, candidate scanning and lightweight `due()` evaluation can never leak row locks onto unrelated Runs.
   - Removes `FOR NO KEY UPDATE SKIP LOCKED` from `placement/candidates.rs::turn()` during Phase 1; Phase 1 uses unlocked snapshot checks only.
   - Returns either a chosen due candidate `(run_id, revision)` or the earliest future timer deadline `MIN(wake_at)` when no candidate is immediately due.
2. **Phase 2 — Short single-candidate claim transaction**:
   - Opens a short write transaction only when Phase 1 selects a due Run.
   - Acquires `FOR UPDATE SKIP LOCKED` (or `NOWAIT`) on that single `task_executions` row, re-verifies revision, eligibility, `due()`, and `placement_turn`, and commits the `RunLease` (or releases immediately and advances to the next candidate on contention or stale state).

### 2. Indexed `wake_at` column and event-aware SQL pre-filtering

Push timer and event-watch filtering into indexed SQL on `task_executions` without missing event-driven wakes of `WAITING` Runs:

- Add an indexed `wake_at` (`TIMESTAMPTZ NULL`) column to `task_executions` representing the earliest timer due instant for a `WAITING` Run (`NULL` when non-`WAITING` or immediately eligible).
- Phase 1 SQL selects only candidate Runs matching at least one of:
  1. `phase != 'WAITING'` or `control = 'CANCELLED'`;
  2. `wake_at IS NOT NULL AND wake_at <= NOW()` (timer due);
  3. An unsettled `run_activations` obligation (`pending` / `deferred`) or unread `run_inputs` (`inbox_head_seq > observed_input_seq`) exists for the Run.
- Every event producer that can wake a `WAITING` Run (new `run_inputs`, team/thread events, approval decisions, human responses, operation completion, dependency satisfaction) records an activation obligation (`run_activations` or wake signal) in its committing transaction, aligning with ADR 0167.
- A bounded **60-second safety-net cap** preserves a periodic full `WAITING` audit scan so any unforeseen producer omission cannot cause an unbounded missed wake.

### 3. Idle wakeup via NATS `ActivationTransport`, `MIN(wake_at)` bounded sleep and in-process `Notify`

Keep idle worker wakeup aligned with each Cell's existing NATS JetStream transport (ADR 0167, ADR 0198) and strict PostgreSQL connection budgets (ADR 0152):

- When Phase 1 finds no due Run, the recovery loop sleeps for `min(earliest_wake_at - now, safety_net_cap)` (capped at 60 s in `event_driven` mode and at a shorter bounded cap in NATS `fallback` mode) instead of busy-scanning.
- Incoming NATS activation deliveries and in-process `tokio::sync::Notify` signals interrupt the sleep immediately.
- Do **not** open a dedicated per-worker PostgreSQL `LISTEN/NOTIFY` (`PgListener`) connection.

### 4. Lateral audit of sibling `SKIP LOCKED` sweeps (PR 5–6 of the #2016 stack)

1. **PR 5**: `task_executions.wake_at` schema migration and backfill, `READ ONLY` Phase 1 discovery, moving `placement_turn` lock verification to Phase 2, and SQL pre-filter contract tests verifying exact agreement with domain `due()`.
2. **PR 6**: `MIN(wake_at)` bounded sleep + in-process `Notify` coordination, 60-second safety-net recovery audit, and lateral sweep audit across `execution/activation/repositories/durable.rs`, `workspaces/repositories/duties.rs`, `workspaces/repositories/duty_events.rs`, `execution/repositories/reclamation.rs` and `placement/candidates.rs` to confirm no other sweep holds bulk row locks across per-row queries or external I/O.

## Considered Options

- **Keeping a single read-write transaction with savepoints (as in PR #2007).** Rejected as the permanent architecture: un-due `WAITING` Runs still trigger per-row `due()` queries on every scan, and helpers called inside `due()` (such as `placement/candidates.rs::turn()`) can silently acquire and retain row locks in the same transaction.
- **Adding PostgreSQL `LISTEN/NOTIFY` (`PgListener`) per worker.** Rejected: each Cell already runs NATS JetStream for cross-process event-driven activation (ADR 0167, ADR 0198), while adding one persistent PostgreSQL connection per worker consumes ADR 0152's tightly budgeted `max_connections` headroom (`deploy/helm/aidash/templates/_workload.tpl`) solely to optimize NATS-outage fallback latency.
- **Filtering only pure-timer waits in SQL while always scanning `TaskWait` rows.** Rejected: the #2001 OCR rig spin occurred precisely while all four Runs were in `TaskWait` with a one-hour `wake_at`; excluding `TaskWait` from SQL pre-filtering would keep N+1 event queries running on every idle scan.

## Consequences

- Idle workers waiting on `WAITING` Runs drop from continuous ~99% CPU spin and 144–200 ms `FOR UPDATE` bursts to zero row locks during discovery and bounded sleep until the earliest `wake_at` or NATS wakeup.
- Phase 1 running under PostgreSQL `READ ONLY` turns accidental lock acquisition during candidate evaluation into an immediate database error caught by tests.
- Every event path that can unblock a `WAITING` Run is explicitly contracted to emit an activation obligation, backed by contract tests and the 60-second safety-net scan.
