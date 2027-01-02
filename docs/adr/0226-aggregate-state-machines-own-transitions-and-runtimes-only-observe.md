---
status: accepted
---

# Aggregate state machines own transitions and runtimes only observe

Decided on 2026-12-19 in the #1934 grilling. Builds on [ADR 0217](0217-the-server-runs-the-task-layer-state-machines-and-the-runner-only-observes.md), [ADR 0218](deprecated/0218-subnode-journal-owns-stop-and-settle-effects.md), [ADR 0220](0220-local-transactions-have-one-owner-and-publish-events-at-commit.md) and [ADR 0222](deprecated/0222-a-card-s-team-state-has-one-writer.md).

In live verification of the #1818 stack, a conducted child Run paused on `ContextUnreducible` with zero `human_requests`, its Task stayed `RUNNING`, its Work Queue held its slot, the waiting Conductor stayed asleep until the one-hour ceiling, and the Kanban stayed in `Doing` (#1934). Even after moving Task Layers (#1731) and Subnode Journal stop/settle (#1732) into domain state machines, the stall occurred at the seam between state machines: every component made a locally valid transition, yet no actor held responsibility for making the next step of progress.

## Decisions

### 1. Aggregate-scoped domain state machines connected by typed contracts

Keep state machines aligned to ownership and lock boundaries rather than merging them into one global machine or letting ad-hoc table machines proliferate.

- **Core aggregates** live as pure transition functions in `aidash-domain` that take canonical state and a typed event (with time passed as data) and return the next state plus explicit typed effects or commands:
  1. **Run execution** ([ADR 0227](deprecated/0227-run-execution-state-machine-interventions-and-card-progress-ownership.md))
  2. **Subnode Journal / Team / Work Queue** ([ADR 0218](deprecated/0218-subnode-journal-owns-stop-and-settle-effects.md), amended in ADR 0227)
  3. **Task Pod / Task Layer / Checkpoint / Storage** ([ADR 0217](0217-the-server-runs-the-task-layer-state-machines-and-the-runner-only-observes.md))
  4. **Activation**, **Card Settlement / Failure Delivery**, **Durable Operations**, **Tool Invocations**, **Capability Approvals** and **Shared Dependency Outages** ([ADR 0228](0228-side-effect-approval-outage-and-distributed-protocol-state-machines.md))
- **Typed contracts across boundaries.** Downstream subsystems never interpret raw columns (`phase`, `control`, `pending` JSON, `causes`) to infer lifecycle semantics. They consume typed queries derived from the owning machine's canonical state.
- **Durable progress-responsibility handoff.** Cross-aggregate coordination inside a Card is owned by the [Card Writer](deprecated/0222-a-card-s-team-state-has-one-writer.md), which serializes Settle Requests, team-stop effects and Intervention requests without routing routine worker steps or heartbeats through the Card lock. Settle Requests preserve FIFO order (ADR 0222), Interventions preserve per-Run causal order and deduplication, and Card Writer guarantees fair turns across request kinds rather than a single global cross-type FIFO order (so an undeliverable notice cannot starve Settle, and parallel workers never contend on a Card-wide sequence).

### 2. Global liveness invariant

For every unfinished piece of work, an owner and an actionable condition for the next step of progress must exist. Whenever automatic progress is not guaranteed, an eligible resolver must be able to observe the **Intervention** and act on it.

### 3. Runtime state stripping boundary

Extend ADR 0217's discipline ("the server database is the only source of truth; runtimes only observe") across the codebase with an explicit line between authoritative lifecycle state (stripped) and physical/concurrency/ephemeral state (kept).

**Strip transition decisions and duplicate lifecycle state from:**

- `aidash-harness` (`agent.rs`, `recovery.rs`): executes one step and reports a typed `StepObservation`; never decides `PAUSED`, `WaitingState`, retry or failure transitions directly.
- `run_state/persistence.rs` and `store.rs`: eliminate event-name string switches (`"execution.repeat_paused"`, `"model.completed"`, etc.) that govern lease retention, retries, outages, `Current Wait` or control mutations.
- `RunCauses`: diagnostic-only; never acts as an execution, scheduling or restore gate (including `causes.current_wait.kind = "settle"` and `tenant_deletions.rs` matching `causes.current_wait.detail`).
- Egress and Preview gateways (`scope_egress.rs`, `live_previews.rs`) and `tenant_deletions.rs`: submit typed events through authorized transition entry points instead of mutating `task_executions` lifecycle columns directly.
- Database triggers: keep invariant guards and fences (`atomic_write_guard`, cycle guards, monotonic `control_revision`), but strip implicit state transitions (such as `0076_run_control_trigger.sql` silently assigning `control_source = 'system'`).
- Runner (`external_agent_jobs.py` and command execution): strip lifecycle decisions (approval wait, cancellation finality, retry policy) into server-owned domain machines.
- Read paths (`kanban.rs`, `plan.rs`, `expert.rs`, `outbox.rs`, `migration.rs`, Web UI): strip ad-hoc column/JSON interpretation in favour of domain-derived contracts and projections.

**Keep (do not strip):**

- `tasks.status`: Task owns an independent lifecycle (pre-Run `Open`/`Claimed`, `Failed -> Open`, follow-up Runs, Ask continuity across Runs) and is not reduced to a projection of Run state.
- Runner and Node Guard physical fact logs (`runner_journal.py`, exit codes, ACP history buffers, PID-reuse stamps): needed to prove whether an external side effect happened across network loss (#1195). Rule: _keep physical facts, never lifecycle decisions_.
- ADR 0222 concurrency and serialization scaffolding (`run_leases`, `run_inbox_heads`, `card_heads`, `settle_requests`, `card_effects`).
- Indexed SQL candidate filters in dedicated repositories (Activation, Kanban), provided contract tests verify agreement with the domain predicates.
- Ephemeral in-memory execution state and re-derivable caches (`RecoveryCursor`, notification channels, active HTTP/inference streams).

### 4. Three-layer verification strategy

Verification gates are defined by **required properties** rather than a fixed count of models:

1. **Layer 1 — Local FSM checks.** Each aggregate machine uses `proptest_state_machine` or single-machine Stateright to verify illegal states are unrepresentable, terminal Runs never re-run, stale workers cannot overwrite newer control decisions, `Terminal Cause` is never overwritten by retries, and uncertain external side effects are never silently replayed.
2. **Layer 2 — Cross-boundary model verification.** Use small focused Stateright models across aggregate boundaries (e.g., `Run × Activation`, `Run × Card Writer`, `Run × Journal × Conductor`, `Queue × Expert × Run`, `Operation × Invocation`, `Approval × Run`) under duplicate, delayed, reordered messages and crashes. Assume worker/delivery fairness, never assume a human replies—under silent humans, liveness requires reaching a state where an authorized resolver observes and can act on the Intervention. Across the suite, verify five mandatory properties:
   1. No resolvable Intervention remains unnotified or invisible.
   2. The same unresolved Intervention never repeatedly wakes a Conductor.
   3. Delayed cancellation or resolution never overwrites a newer human stop or decision.
   4. A Run that returned its Work Queue Slot never executes before re-admission completes.
   5. An uncertain external side effect never becomes replayable through a change of owner or migration.
3. **Layer 3 — Real PostgreSQL contract tests and static checks.** Verify SQL triggers (`0310_run_causes_stints.sql`, `0301_stint_end_trigger.sql`), indexed SQL candidate queries, JSON persistence compatibility, permission filters and concurrency under PostgreSQL—including P0 contention tests proving 50 parallel Readers inside one Card can commit pauses/Interventions while `card_heads` is held by another connection, and testing `FOR UPDATE` vs `run_inbox_heads` FK interactions, reverse-order Open→Resume→Reopen delivery, and Tenant deletion/purge races. Extend `scripts/static_checks.py` (within the 3-minute CI `scope` job) to enforce authorized writers for Intervention and lifecycle tables, forbid worker mutations of handoff queues or Card-keyed deduplication UPSERTs, forbid Card Writer DML on `run_interventions` or locking reads of source Runs during delivery, forbid locking reads in Kanban/Task Plan projections, and verify RLS, allowed FKs and tenant/node purge classification.

### 5. Incremental delivery as stacked PRs

Deliver the migration as a **stacked PR chain** rooted on `fix/issue-1847-scratch-heartbeats`, ensuring PR 1 solves #1934 self-contained without waiting for full FSM refactoring and without introducing throwaway string switches:

1. **PR 0 (Docs / ADRs)**: ADR 0226, ADR 0227, ADR 0228 and `CONTEXT.md` updates.
2. **PR 1 (Phase 1 — #1934 self-contained permanent fix)**: Shared typed Intervention judgment and persistence (`run_interventions`, `card_intervention_requests`), Card Writer delivery/retry/dedup/5-second sweep, **ADR 0218 stop-authority amendment** across `stops.rs`, `journal.rs`, `effects.rs`, `reconcile.rs` and `teams.rs`, Task Plan (including Work Queue internal Participants) and Kanban visibility (decoupled from `thread_retention`), and `ExternalAgentAllowance { resets_at: None }` visibility. Work Queue slots remain held in PR 1. Does not adopt the temporary `FailureDelivery` conversion from verification commit `41fccec0e6`.
3. **PR 2 (Phase 2 — Run FSM core)**: `RunSlot` + `RunTransition` + `RunEffects` reusing PR 1's Intervention judgment and persistence contract; eliminate `persistence.rs` / `store.rs` string switches; `WaitingState::Settle` with pre-settle resume-state preservation, in-flight `settle_requests` migration, Stint-end (`0310`)/Task-Layer (`0301`) trigger alignment and simultaneous cutover of all Settle gates; strip transition decisions from `aidash-harness`.
4. **PR 3 (Phase 3 — Responsibility transfer and boundaries)**: Separated Activation (`Obligation`) and Settlement/Failure Delivery machines, non-cyclic `WaitGraph` checks, stripping Gateway direct updates and implicit DB trigger transitions, generalizing Card Writer dispatch, and cross-boundary model + PostgreSQL contention tests.
5. **PR 4 (Phase 4 — Subnode Journal outer edges)**: Safe Work Queue Slot parking/return with Resume-vs-re-admission gating, Intervention queue pause (separate from existing circuit breaker), Shared Expert and Collector Outbox six-axis adoption, scoped ACP `HoldReleased`, and **local-only** safe Topology Migration.
6. **PR 5 (Phase 5 — Operations, Invocations, Approvals, Outages)**: Separated Operation / Invocation / Approval machines (keeping ADR 0075 refusal semantics) and lightweight Human Request lifecycle, `outages.rs` domain extraction, and per-Item bounded Work Queue Throttle (amending #1403 decision 10).
7. **PR 6 (Phase 6 — Tier 2 protocols)**: Distributed protocol hardening (including **remote** Topology Migration stop-confirmation and recovery, Federation 2PC, Remote Execution, Agent Generation, Duty/Event Delivery, Node/Tenant Deletion keeping ADR 0061/0083) and local-recovery / per-pipeline typed states (Live Preview, OAuth/Plan refresh recovery, tus assembly, Knowledge/Drives).

## Considered Options

- **Single unified state machine (God FSM).** Rejected: even if persistence locks were split from a single formal model, coupling unrelated lifecycles (Pods, Runs, Cards, Outages, Federation) multiplies change blast radius and makes model checking intractable.
- **Naive independent FSMs per table.** Rejected: reproduces #1934-class seam bugs where each machine is locally valid while system-wide progress responsibility vanishes.
- **External durable workflow engine or full system-wide event sourcing.** Rejected: conflicts with PostgreSQL RLS, per-transaction authority rechecks and atomic commit guarantees (ADR 0216, ADR 0220), and imposes excessive replay overhead on high-frequency Run steps.
- **Reducing `tasks.status` to a pure projection of Run state.** Rejected: Tasks exist before Runs, reopen from `Failed`, span multiple Runs, and retain independent ownership.

## Consequences

- PR 1 alone guarantees that on an OCR-class failure the pause reason is visible, the Conductor wakes once, human stops cannot be bypassed, and restarts never drop progress responsibility.
- Every phase lands with its corresponding property checks, PostgreSQL contract tests and `static_checks.py` guards so regressions cannot re-enter through ad-hoc SQL or harness branches.
- Downstream read views (`Kanban`, `task_plan_read`, Web UI) become pure projections of domain contracts rather than parallel re-implementations of lifecycle rules.
