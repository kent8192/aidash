---
status: accepted
---

# Activation scans discover candidates read-only and sleep until due

Decided on 2026-12-20 in the #2016 grilling and revised after advisor review and PR #2032 feedback. Builds on [ADR 0152](0152-tenant-work-shares-database-connections-during-a-shortage.md), [ADR 0167](0167-the-activation-stream-holds-one-message-per-unsettled-activation.md), [ADR 0198](0198-cells-of-plain-postgresql.md), [ADR 0220](0220-local-transactions-have-one-owner-and-publish-events-at-commit.md), [ADR 0226](0226-aggregate-state-machines-own-transitions-and-runtimes-only-observe.md), [ADR 0228](0228-side-effect-approval-outage-and-distributed-protocol-state-machines.md) and [ADR 0256](0256-database-locks-follow-a-typed-repository-wide-hierarchy.md).

During live OCR rig verification (#1819), `activation::lease` / `fair_page()` locked up to 128 candidate `task_executions` rows with `FOR UPDATE SKIP LOCKED`—including `WAITING` Runs whose `wake_at` was an hour away—and held those locks for 144–200 ms per scan while `due()` issued sequential per-row queries (#2001). Workers spun at ~99% CPU and starved Work Queue `lock_for_queue` (`FOR NO KEY UPDATE NOWAIT`) with SQLSTATE `55P03`. Lateral audit also revealed that `placement/candidates.rs::turn()`, invoked from inside `due()`, acquired `FOR NO KEY UPDATE SKIP LOCKED` on older `task_executions` / `core_operations` rows during candidate evaluation, leaking locks even when `fair_page()` itself was unlocked (PR #2007).

## Decisions

### 1. Two-phase transaction split with a `READ ONLY` discovery phase and placement admission boundary

Separate candidate discovery from lease acquisition across **two independent database transactions**:

1. **Phase 1 — `READ ONLY` candidate discovery**:
   - Opens a PostgreSQL `READ ONLY` transaction (one repeatable snapshot, checked against the unit's Visibility Epoch without the gate's lock, ADR 0153) behind a dedicated read-only discovery interface that exposes neither row-locking queries nor advisory locks.
   - Removes all `FOR NO KEY UPDATE SKIP LOCKED` probes from `placement/candidates.rs::turn()` during Phase 1; Phase 1 uses unlocked snapshot reads only.
   - Returns either a prioritized batch of candidate `(run_id, revision)` pairs (with bounded lookahead when a full page is nonproductive) or the earliest future wake instant when no candidate is immediately due.
2. **Phase 2 — Short single-candidate claim transaction and atomic placement admission**:
   - Opens a short write transaction only when Phase 1 selects a due Run.
   - Acquires `FOR UPDATE SKIP LOCKED` (or `NOWAIT`) on that single `task_executions` row, re-verifies revision, eligibility, and domain `due()`, and commits the `RunLease` (rolling back immediately on contention or stale state).
   - **Placement admission (resolving PR #2032 P2)**: Do **not** call the existing `placement/candidates.rs::turn()` unchanged after locking the chosen Run—that function locks older `task_executions` and `core_operations` rows, breaking single-candidate locking and risking same-tier ordering inversions against ADR 0256. Instead, Phase 1 performs an unlocked placement eligibility check, and Phase 2 enforces placement fairness via a **short Tenant + Scratch Space admission lock boundary** (registered explicitly in ADR 0256's DAG, shared by both Runs and prepared `core_operations` commands). Under that short admission boundary, Phase 2 checks older eligible work from committed state, preserves the existing rule that a contended/locked older candidate may be passed over without resetting its original `since` timestamp, commits the lease/claim, and releases the admission lock immediately without locking unrelated candidate rows.

   - **Contended older candidates are found by a rolled-back `SKIP LOCKED` probe** (amended 2026-12-23, #2016 review). Whether another transaction is working on a row right now is no committed fact: the committed row of a candidate that is being claimed looks exactly like that of one nobody touches. Without the answer, Phase 2 would either wait behind an owner that is already being served, or let a younger owner pass an older one that is free. The probe is bounded:
     - It runs only in Phase 2, after the caller holds the Tenant + Scratch Space admission lock, and only for due candidates of the same Tenant and Scratch Space that are older than the caller's.
     - It locks one row at a time with `FOR NO KEY UPDATE SKIP LOCKED`, so it never waits, and it goes through the ADR 0256 tracker like any other lock.
     - It runs inside a savepoint that is rolled back before the answer is used. No lock on another owner's row outlives its own probe, and no candidate row is written, so `since` stays as it was.
     - It stops at the first free older candidate, and the caller then gives up its turn.

### 2. Sound-superset SQL pre-filtering with explicit wake state (never missing a `due()` wake)

Follow ADR 0226's ownership rule: **domain `due()` remains the authoritative readiness predicate; Phase 1 SQL is a sound superset** (zero false negatives for any Run that `due()` considers runnable now; small bounded false positives are acceptable, measured, and rejected cheaply in Phase 2).

1. **Explicit wake classification and effective `next_wake_at` on `task_executions`**:
   - Do not overload `wake_at = NULL` to mean non-`WAITING`, immediately runnable, indefinite waits (`Approval` / `ExternalAgentAllowance { resets_at: None }`), unmigrated rows, and decode failures all at once.
   - Persist an explicit wake classification (`wake_kind`: `immediate` | `timed` | `event_only` | `repair`) alongside an indexed effective timestamp **`next_wake_at` (`TIMESTAMPTZ NULL`)**.
   - `next_wake_at` represents the **earliest effective timer instant** across all time-based conditions in `due()`: `WaitingState` deadlines (`wake_at`, `deadline`, `resets_at`), retry backoff (`retry.at`), placement retry deadline, remote Home poll interval (`updated_at + home_poll.delay()`), `Approval.expires_at`, and the 2-second coalescing delay of `team_event_after` / `thread_event_after`.
   - Unmigrated / malformed rows default to `immediate` / `repair` so invalid-state repair is never hidden.
   - A Run in a Settle Wait is `event_only` without a timer, because only the Card Writer ends that state. A Run held by an External Agent Profile (ADR 0252) is `event_only` while its own subscription to that hold is waiting, and `immediate` once the hold is resolved. A Run that waits for its Conductor's reply is woken by that reply and by no other input. The SQL and `due()` apply the same rules.
2. **Exact producer contract for every `WaitingState` wake condition**:
   - Every event producer that can wake a `WAITING` Run (`run_inputs` admission including `included_input_seq` and team-wait filtering, team/thread events with their 2-second coalescing window, `human_requests` answers, `Approval` decisions/deletions, `core_operations` completion/removal, task dependency satisfaction) updates the waiting Run's wake eligibility (recording a due `run_activations` obligation or updating `wake_kind`/`next_wake_at`) in its committing transaction, aligning with ADR 0167.
   - Phase 1 SQL distinguishes **due `run_activations` obligations** (`state IN ('pending', 'deferred') AND (due_at IS NULL AND immediate OR due_at <= NOW())`) from future-scheduled deferred obligations (`due_at > NOW()`) and indefinite defers, so a `WAITING` Run with a 1-hour deferred obligation is never rescanned every tick.
   - For unread inputs, Phase 1 queries `run_inputs` directly via its `(run_id, seq)` index rather than relying on a nonexistent column on `run_inbox_heads` (`0312_run_inbox_heads.sql` is a pure lock-head table).
3. **Fairness ordering and index-backed union**:
   - Compute fair-share ranking in the order: **candidate pre-filter -> per-Run deduplication -> per-Card `row_number()` ranking -> keyset pagination with bounded lookahead on a full nonproductive page**. Filtering before `row_number()` prevents 100 future-waiting Runs in Card A from pushing Card A's single due Run behind Card B's queue.
   - **The walk over the line goes in rounds** (amended 2026-12-23, #1860). A round begins when a scan reads the line from its front. A scan that resumes at the cursor passes over every Run that changed after its round began, and the next round starts once no other Run is left. Otherwise a Run that is due again after every step comes up behind the cursor each time, and the older Runs in front of it wait for as long as it stays due.
   - Prefer index-backed candidate branches (separate indexed arms for `immediate`/`repair`, `next_wake_at <= NOW()`, due `run_activations`, and unread `run_inputs` verified with PostgreSQL `EXPLAIN ANALYZE`) over an unindexable monolithic `OR` predicate.
4. **60-second safety-net full `WAITING` audit**:
   - Maintain a bounded 60-second safety-net full `WAITING` audit scan with **its own independent cursor** (so it walks the full table rather than repeating only the first 128 rows) to recover from any unforeseen producer omission.

### 3. Idle wakeup via NATS `ActivationTransport`, bounded sleep and in-process `Notify`

Keep idle worker wakeup aligned with each Cell's existing NATS JetStream transport (ADR 0167, ADR 0198) and strict PostgreSQL connection budgets (ADR 0152):

- When Phase 1 finds no immediately claimable Run, the recovery loop computes the next wakeup deadline from the minimum of: `MIN(next_wake_at)`, due `run_activations.due_at`, expiring `run_leases.until`, retry/placement deadlines, and the safety-net cap (60 s in `event_driven` mode; shorter bounded cap in NATS `fallback` mode).
- **Anti-spin and lost-wakeup invariants**:
  - Past-due rows that are currently unclaimable (e.g., capability mismatch, contention, or active lease) never trigger a zero-duration sleep loop; apply a bounded minimum retry floor.
  - Register the in-process `tokio::sync::Notify` waiter **before** the final state check prior to sleeping so notifications arriving between scan and sleep are never lost.
  - Keep NATS targeted claim delivery independent of the 60-second recovery sleep.
  - Hold no database connection, transaction, or unnecessary step admission permit while sleeping.
- Do **not** open a dedicated per-worker PostgreSQL `LISTEN/NOTIFY` (`PgListener`) connection.

### 4. Lateral audit of sibling `SKIP LOCKED` sweeps (PR 5–6 of the #2016 stack)

1. **PR 5**: `task_executions` (`wake_kind`, `next_wake_at`) migration and backfill, producer wake-obligation table covering every `WaitingState` variant, `READ ONLY` Phase 1 discovery with pre-filter-before-`row_number()` fairness and bounded lookahead, Tenant+Space Phase 2 placement admission boundary, and PostgreSQL `EXPLAIN ANALYZE` + sound-superset contract tests.
2. **PR 6**: Bounded sleep over all deadline sources + lost-wakeup-safe in-process `Notify` + independent-cursor 60-second audit + lateral sweep audit across `execution/activation/repositories/durable.rs`, `workspaces/repositories/duties.rs`, `workspaces/repositories/duty_events.rs`, `execution/repositories/reclamation.rs` and `placement/candidates.rs`.

## Considered Options

- **Calling existing `placement/candidates.rs::turn()` unchanged inside Phase 2.** Rejected (PR #2032 P2): it locks older `task_executions` and `core_operations` rows with `FOR NO KEY UPDATE SKIP LOCKED`, breaking single-candidate locking and violating ADR 0256's resource ordering.
- **Requiring exact equivalence between Phase 1 SQL and domain `due()`.** Rejected: duplicates all `due()` domain rules in SQL, violating ADR 0226; a sound superset with Phase 2 authoritative `due()` recheck guarantees zero missed wakes while keeping domain logic owned by `aidash-domain` / `aidash-application`.
- **Adding PostgreSQL `LISTEN/NOTIFY` (`PgListener`) per worker.** Rejected: each Cell already runs NATS JetStream (ADR 0167, ADR 0198), and adding a persistent DB connection per worker consumes ADR 0152's tight `max_connections` budget (`deploy/helm/aidash/templates/_workload.tpl`).
- **Using `wake_at IS NULL` for both non-`WAITING` and indefinite waits.** Rejected: conflates immediately runnable Runs, unmigrated/invalid Runs, and indefinite `Approval`/`ExternalAgentAllowance` waits.

## Consequences

- Idle workers waiting on `WAITING` Runs drop from continuous ~99% CPU spin and 144–200 ms `FOR UPDATE` bursts to zero row locks during discovery and bounded sleep until the earliest effective wake deadline or NATS wakeup.
- Phase 1 running under PostgreSQL `READ ONLY` plus a read-only discovery interface turns accidental lock acquisition during candidate evaluation into an immediate error caught by tests.
- Placement fairness is preserved across Runs and `core_operations` without holding locks on unrelated candidate rows.
