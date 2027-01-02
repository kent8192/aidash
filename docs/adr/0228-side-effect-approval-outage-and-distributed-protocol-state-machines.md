---
status: accepted
---

# Side-effect, approval, outage and distributed protocol state machines

Decided on 2026-12-19 in the #1934 grilling. Implements the remaining Tier 1 and Tier 2 boundaries of [ADR 0226](0226-aggregate-state-machines-own-transitions-and-runtimes-only-observe.md), complementing [ADR 0227](deprecated/0227-run-execution-state-machine-interventions-and-card-progress-ownership.md). Builds on [ADR 0060](0060-tenant-deletion-cancels-work-and-revokes-only-outward-grants.md), [ADR 0061](0061-tenant-purge-follows-the-table-classification-and-keeps-audit-history-for-a-finite-period.md), [ADR 0075](0075-tool-call-approvals-join-capability-approvals-and-every-approval-resumes-the-exact-call.md), [ADR 0083](0083-node-deletion-is-recoverable-and-releases-capacity-before-purge.md), [ADR 0123](0123-a-worker-gets-its-own-expired-lease-back-after-a-database-outage.md), [ADR 0167](0167-the-activation-stream-holds-one-message-per-unsettled-activation.md), [ADR 0193](deprecated/0193-work-queues-separate-dynamic-parallelism-from-topology-and-agents.md) and [ADR 0214](0214-every-event-is-recorded-first-and-a-duty-trigger-is-a-subscription-to-recorded-events.md).

## Decisions

### 1. Tier 1 separated protocols (Phases 3 and 5)

Keep each of the following as its own bounded aggregate machine in `aidash-domain` rather than merging them into the Run machine or into each other:

1. **Activation (`Obligation`)**: Owns durable delivery of runnable responsibility so that **at most one worker holds active execution authority at a time** (matching ADR 0123 and ADR 0167)—covering claim, supersession on newer transitions, deferral, lease recovery, broker republication and capability mismatch. Run decides _when_ it can resume; Activation ensures runnable responsibility is delivered without dropping wakes or admitting duplicate active workers.
2. **Card Settlement and Failure Delivery**: Owns `settle_requests` and `FailureDelivery` progression—Card Writer serial execution, backoff retries, terminal `SettleFailed` after bounded non-transient failures, explicit responsibility handback to a worker when a Settle cannot be recorded, and Authority Pause during Failure Delivery.
3. **Durable Operations (`core_operations`)**: Replaces string states (`"prepared"`, `"submitted"`, `"running"`, `"cancelling"`, `"withdrawn"`, etc.) with a typed domain FSM owning external dispatch uncertainty, cancellation convergence and writer epoch/generation fencing. Runner keeps physical execution fact logs (`runner_journal.py`) and decides no transitions.
4. **Tool Invocations (`invocations`)**: Separate from Durable Operations (different lifetimes: one Invocation may span retries/reconciliation and owns per-call replayability and `UNRECORDED` fencing per #1195).
5. **Capability Approvals (`approvals`)**: Replaces string states (`"pending"`, `"awaiting_home"`, `"approved"`, `"consumed"`, `"denied"`, `"revoked"`, `"closed"`) with a typed FSM explicitly modelling single-consumption, expiry and revocation races. **Preserves ADR 0075's existing contract**: an approval that becomes `Expired` or `Revoked` before consumption returns `ToolCallApproval::Refused(...)` to the model so the Run continues and existing per-call idempotency keys (`approvals.rs`) remain intact—no silent automatic re-request and no blanket conversion into `Authority Pause`.
6. **Human Requests (`human_requests`)**: Kept as a lightweight typed lifecycle (pending, answered, expired/closed, transferred on Topology Migration per ADR 0213), separate from Approvals and **not** overloaded as a catch-all table for system Interventions.
7. **Shared Dependency Outages (`dependency_outages`) and per-Item bounded Work Queue Throttle**: Extract `Open` and `ProviderRelease` (representative election, lease, release cohort, idle expiry, safety-net cadence) from `server/src/apps/execution/repositories/outages.rs` into a pure domain FSM. Amend #1403 decision 10 with a **per-Item** sustained Throttle elapsed-time bound (`OUTAGE_BOUND`, 24 hours): when a single Work Queue Item stays continuously throttled past its bound, only that Item escalates to `PAUSED` + Intervention. Do **not** automatically propagate a single Item's 429 into tenant-wide Shared Dependency Outage, preserving AIMD concurrency backoff and ADR 0193's circuit-breaker exclusion.

### 2. Tier 2 distributed and irreversible protocols (Phase 6a)

Tighten existing transition rules in `aidash-domain` and verify cross-boundary crash recovery without rewriting working protocols into new event-sourced journals:

- **Federation Atomic Transactions (2PC)**: Replace remaining string `phase` fields (`LocalStatus.phase`, history/wire projections) with typed enums and model-check crash recovery across Commit → Visibility → Complete.
- **Remote Execution Admission**: Connect Home/Receiver control synchronization (Pause, Safety Stop, Decline, Intervention) to ADR 0227's six-axis Run contracts so a paused remote child Run surfaces its Intervention to Home.
- **Remote Topology Migration**: Connect `topology/migration/nodes.rs` (Prepare / Commit / Abort / Recovery) to remote stop confirmation and the Run `Handoff readiness` contract under ADR 0213, enforcing human-stop and Safety Stop non-bypassability.
- **Agent Generation**: Consolidate `GenerationRequestStatus`, `prepared`, and `generation_remote_dispatches` into one typed transition table verifying quota release, authority retirement and remote cancellation on every terminal path.
- **Duty / Event Delivery**: Model the ADR 0214 boundary from recorded event intake through trigger subscription to Task start, covering duplicates, cancellation and missed starts.
- **Node and Tenant Deletion / Purge (preserving ADR 0060, ADR 0061 and ADR 0083)**: Model the existing `node_purge/preflight.rs` stop-confirmation gates (Run cancellation, lease drain, generation quota settlement, Live Preview termination proof, `core_operations` runner acknowledgement, atomic journal dependencies) as a typed FSM. Preserve ADR 0061 and ADR 0083: irreversible Purge never bypasses stop proofs (`no guessed ACK or TTL`, no new `force-retire` authority); prolonged stalls surface to Deployment Administrators as `stalled` per ADR 0061 while retries continue.

### 3. Tier 2 local-recovery protocols and typed async pipelines (Phase 6b)

Scope state machines narrowly to genuine concurrency/recovery races instead of creating a full FSM per table or forcing premature unification:

- **Live Previews (`live_previews`)**: Type the DB state column with `preview/live.rs::State`, eliminate invalid `(State, StopReason)` combinations, strip direct gateway state mutations, and connect Run Cancel / Tenant Deletion / idle-and-absolute timers through the domain transition function.
- **Knowledge and Drives async pipelines** (`memory_records`, `embedding_attempt`, `reembedding`, `semantic_remote_operations`, `drives` publication and indexing): Do **not** force a single universal async-job FSM before commonality is proven (Drive publication under ADR 0182 has distinct read-verification and merge rules from memory embedding). Replace each pipeline's `state: String` with a domain-typed enum and transition function, sharing only low-level claim, lease, bounded-retry and purge-fence helpers. Jobs exhausting retries end as terminal `Failed` (retryable by operator action, never polluting Run Interventions); active Runs needing required context surface their own failure/Intervention fail-closed under ADR 0059.
- **OAuth and Plan Connection token refresh**: Keep normal active/expired states as simple typed enums; model only the uncertain refresh/rotation recovery protocol (`Intent → Receipt → Secret Version → DB Commit`) as a small domain FSM.
- **tus Upload assembly**: Keep normal chunk ingestion unchanged; model only the final assembly / resume / expiry-cleanup race as a small domain FSM.

### 4. Tier 3 — Explicitly excluded from full FSM refactoring

Keep as typed enums with simple transition checks or database constraints (no Command/Effect FSM or model checking):

- Routine credential and secret enabled/disabled/revoked states
- Catalog Approval Requests and simple single-step approval/denial/withdrawal requests (Dashboard registration, Desktop handoffs)
- Read-only projections (`Kanban` column, `Task Plan` display status/progress, Run diagnostics and elapsed timers)

## Considered Options

- **Auto-re-requesting expired Capability Approvals or converting all revocations into `Authority Pause`.** Rejected: breaks ADR 0075's refusal-to-model contract, per-call idempotency keys (`approvals.rs`), and ADR 0118/0120 decline/liftability rules.
- **Escalating single Work Queue Item `Throttle` responses into tenant-wide Shared Dependency Outage.** Rejected: risks halting healthy Runs on the same provider; a per-Item 24-hour bound closes the infinite-loop gap without widening blast radius.
- **Adding a Deployment Administrator `force-retire` bypass for Purge stop proofs.** Rejected: weakens ADR 0083's stop-proof guarantees and ADR 0061's orphan prevention; if physical node loss ever requires an emergency bypass, it belongs in a dedicated security/purge ADR of its own.
- **Forcing Knowledge and Drives onto one universal async-job FSM up front.** Rejected: risks over-abstraction across differing publication/merge invariants; per-pipeline typed states with shared low-level helpers capture the safety benefits without distortion.

## Consequences

- ADR 0060, ADR 0061, ADR 0075, ADR 0083 and ADR 0193 remain intact without sneaking breaking policy changes into a state-machine refactoring.
- Every Tier 1 and Tier 2 boundary eliminates untyped `String` transitions while keeping blast radius and verification scoped to real concurrency races.
