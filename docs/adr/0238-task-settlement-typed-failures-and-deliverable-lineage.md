---
status: accepted
---

# 0238. Task Settlement, typed boundary failures, deliverable lineage, and compile-time invariants

Decided on 2026-12-20 in the [#2075](https://github.com/kent8192/aidash/issues/2075) grilling (Q1 to Q11) and revised after independent architecture review. Builds on [ADR 0119](0119-a-second-final-answer-abandons-the-unassigned-tasks-a-run-created.md), [ADR 0160](0160-deliverables-live-in-node-drives.md), [ADR 0173](0173-a-thread-is-one-request-with-one-root-task-a-life-and-a-card.md), [ADR 0177](0177-tasks-choose-their-own-topologies-and-declare-dependencies.md), [ADR 0180](0180-each-task-writes-to-its-own-task-layer-and-folds-on-completion.md), [ADR 0193](0193-work-queues-separate-dynamic-parallelism-from-topology-and-agents.md), [ADR 0196](0196-outside-failures-are-typed-not-flattened.md), [ADR 0212](0212-verifying-an-answered-ask-after-delivery.md), [ADR 0215](0215-work-queues-can-start-items-in-smaller-groups.md), [ADR 0220](0220-local-transactions-have-one-owner-and-publish-events-at-commit.md), and [ADR 0221](0221-a-run-reads-only-its-run-inputs-and-the-recheck-follows-them.md).

> **Note on companion ADR numbering**: Several active PRs currently reserve colliding ADR numbers (`0222` in PR #1862 vs PR #1915 stack, `0226`/`0227` in #1934 vs PR #2055, `0231` in PR #2032 vs PR #2047). Companion decisions below are therefore referenced by both PR/Issue number and file slug rather than by number alone.

## Context

Task reporting, terminal status, retry decisions, deliverable handoffs, and human-facing reports broke repeatedly across boundaries because Aidash lacked an immutable terminal record separated from human prose, flattened failure causes back into strings downstream of ADR 0196, conflated Message IDs with deliverable identity in Task Plans, and allowed bulk queue expansion and status projections to drift (#1736, #1621, #1952, #1510, #1496, #1846, #1848, #1849, #1902, #1342, #1344, #1868).

## Decisions

### 1. Immutable `Task Settlement`, settlement timing, and post-settlement lifecycle facts

- **Separate settlement moment from subsequent lifecycle facts.** Different facts become authoritative at different times and under different owners (Goal Judge verdict in #2074, Run transition in #1934 / PR #2039, Task/held-work settlement in Home / Card Writer, Task Layer Fold at parent next Stint in ADR 0180, Drive publication, Work Queue delivery, and Consumer verification). `Task Settlement` records only the facts authoritative at the terminal transition moment:
  - `AttemptId` (an independent immutable UUID, never `(queue, item_id, attempts)` because PR #1862 resets `attempts` to zero on Breaker Hold resume).
  - `SettlementOutcome`: a single nested enum coupling each subject to **only its valid dispositions**, so impossible pairs (such as `PreStartTermination` with `GoalImpossible`) cannot be represented:
    - `RunAttempt { task_id, run_id, attempt_id, disposition: RunDisposition }` (`Completed`, `CouldNot`, `GoalImpossible`, `BudgetStop`, `Cancelled`, `OrphanedWork`, `Failed(BoundaryFailure)`).
    - `QueueItemAttempt { queue, item_id, attempt_id, disposition: QueueItemDisposition }` (`Completed`, `CouldNot`, `GoalImpossible`, `Cancelled`, `Failed(BoundaryFailure)`).
    - `PreStartTermination { target: PreStartTarget, disposition: PreStartDisposition }` (`Failed(BoundaryFailure)`, `Cancelled`, `Abandoned`) covering open Tasks failed/cancelled before start, abandoned Unassigned Tasks, and unstarted Queue Items cancelled.
  - `ProducedDeliverableManifest`: generation-time immutable `DeliverableId` entries and content digests for outputs produced by that attempt at settlement time.
  - `abandoned_children`: reconciled inside Home persistence (#1952).
  - `unrecorded_calls`: recovered inside the terminal persistence boundary before settlement commits, carrying an individual `invocation_id` per call (#1195, PR #1915).
  - `completion_message_id: Option<Uuid>`: optional link to human-facing Thread prose (#1621).
- **Do not require verified `FoldedOutput` or Drive version inside `Task Settlement`.** Under ADR 0180, child Task Layer Fold may happen only when the parent enters its next Stint, and Drive publication or delivery may occur after generation. Instead, `Folded`, `Published` (Drive version), `Delivered`, and `ConsumerVerified` attach as subsequent immutable facts keyed by the same generation-time `DeliverableId`, and readers join them to distinguish produced, folded, published, and consumer-verified states.
- **Recover `unrecorded_calls` before finalizing `Task Settlement`.** In PR #1915 (`invocation_records.rs` / `store.rs`), remaining `STARTED` invocations convert to `UNRECORDED` during terminal save. Locally, `Task Settlement` finalizes inside the terminal DB transaction _after_ unrecorded-call recovery, never earlier in `aidash-harness`. Consistent with `CONTEXT.md`, an `Unrecorded Call` record itself is immutable and never re-executed; if a person later verifies the external system and chooses to proceed, that verification is recorded as a separate append-only `ExternalEffectAcknowledgement { invocation_id, acknowledged_by, at, note }` fact rather than mutating or deleting the `Unrecorded Call`.
- **Separate current Task/Item state from historical attempt settlements.** An item that failed once and succeeded on retry counts as `completed: 1` in current progress (`QueueProgress`, PR #1905) and `failed_attempts: 1` in attempt history, avoiding double counting.
- **Separate early abandonment recording from final settlement assembly (#1952, ADR 0119).** Remove `run.recovery.early_abandoned_tasks` as a source of truth:
  1. When ADR 0119 commits an early abandonment while a parent cannot yet finish (`AbandonAndWait`), Home records the abandoned child rows authoritatively with `abandoned_by_run_id` / `abandoned_by_attempt_id` in that commit.
  2. When the parent later settles, Home reads all children abandoned by that parent Run/attempt (both early and completion-time abandonments) inside the settlement transaction, writes them into `Task Settlement.abandoned_children`, and generates the published Completion Message's abandonment summary from that Home-committed set rather than pre-formatting prose before Home completion.
- **Two-phase Federation settlement (`settlement_version = 3`).** Remote execution spans two databases and cannot commit in one transaction:
  1. Before sending terminal intent to Home, the executing Node freezes its local external-effect state (`STARTED -> UNRECORDED` recovery) and persists the terminal attempt intent (`AwaitingSettle` / `AwaitingFailureDelivery` in #1934) including the frozen `unrecorded_calls`.
  2. Home validates current grant, revision, input fence, and target `AttemptId`, commits authoritative Task termination, abandonments, and `Task Settlement` (incorporating the executing Node's frozen `unrecorded_calls`), and records the request identity.
  3. Re-deliveries with the same request identity return the committed result idempotently; stale-generation callbacks and post-cancellation races are fenced.
  4. The executing Node reconciles its local state to Home's authoritative settlement result.

### 2. `TerminalDisposition` separated from nested `BoundaryFailure` (#1736, PR #1915)

- **Keep logical outcomes distinct from technical boundary failures.** Preserving #1848 / PR #1915: `CouldNot` (retaining the authorized human-readable reason even when no Completion Message could be stored), `GoalImpossible`, `BudgetStop`, `Cancelled`, `OrphanedWork`, and `Abandoned` stay dedicated disposition variants rather than being folded into `BoundaryFailure`. `RunCauses` tracks current Run state (`current_wait`, `last_transient_error`, current `terminal_cause` derived from or updated atomically with the attempt's `Task Settlement`), while `Task Settlement` holds the immutable attempt history.
- **Origin-indexed nested `BoundaryFailure`.** Instead of two independent `(origin, code)` enums that allow invalid pairings (such as a Provider origin with a Drive code), `BoundaryFailure` is a nested tagged enum (`Runner(RunnerFailureCode)`, `Provider(ProviderFailureCode)`, `GoalJudge(GoalJudgeFailureCode)`, `Tool(ToolFailureCode)`, `Authority(ForbiddenReason)`, `Fold(FoldFailureCode)`, `DrivePublication(DriveFailureCode)`, `Placement(PlacementFailureCode)`, `Budget(BudgetFailureCode)`, `Context(ContextFailureCode)`, `Database(DatabaseFailureCode)`, plus `UnknownProtocol { boundary, redacted_code }`).
- **Explicit failure-time retry classification (`RetryClass`).** Every `BoundaryFailure` and disposition maps exhaustively to a failure-time `RetryClass`:
  - `SameGoalEligible`: transient technical failure (Provider / Summary Stage error, Runner/Pod loss, transient DB/Fold failure).
  - `RequiresGoalOrPlanChange`: `CouldNot`, `GoalImpossible`, confirmed `Deliverable Taint`.
  - `RequiresHuman`: `Authority(ForbiddenReason)`, `BudgetStop`, `UnknownProtocol`, or any unacknowledged `unrecorded_calls`.
  - `Never`: `Completed`, `Cancelled`, `Abandoned`.
    Whether a retry is permitted _now_ is still evaluated at resume time into `AuthorizedResume` (Section 5.3), combining this classification with live authorization, revisions, budgets, external-effect safety, and resource re-checks.
- **Explicit handling of unknown external codes.** External boundaries (such as `ExecutionPodErrorCode::Unknown(String)` or legacy Federation payloads) parse into `UnknownProtocol` (`RetryClass::RequiresHuman`) with redacted diagnostics rather than panicking or silently flattening.
- **Typed `Error::Forbidden(ForbiddenReason)` with three-tier disclosure.** `aidash_application::Error::Forbidden` carries a required `ForbiddenReason` without changing outward HTTP or model text (ADR 0120). Disclosure separates:
  1. **Logs / OTLP**: full origin, code, and source chain.
  2. **Authorized requester and same-Node Conductor**: structured `BoundaryFailure` variant/code, `RetryClass`, and permission-checked detail (omitting hidden ADR 0120 reasons), plus the Thread ID where the failure occurred (#1736).
  3. **Other Nodes, list views, and models**: fixed `public_code` only.
- **Exhaustive mapping tables.** Every boundary mapper (Runner→Server, Provider→GoalJudge, TaskOutcome→Conductor) avoids `_ =>` catch-alls and is guarded by an explicit source-to-target mapping table test (as requested in #1736) so distinct failure codes cannot collapse into one generic variant unintentionally.

### 3. Generation-time Deliverable identity, consumption lineage, and low-noise Taint (#1510)

- **Define generation-time Deliverable identity and consumption edges before Taint.** Current `TaskDependency.version` stores a Message ID (`plan.rs`), and a single Message can mention multiple files or an in-flight producer's confirmed intermediate result. Furthermore, Drive versions, Fold destinations, and delivery targets may only become known _after_ generation. PR 1 therefore separates four distinct concepts:
  1. **`DeliverableId`**: an immutable identifier allocated **at generation time** (bound to the producing `AttemptId` and output kind). It never embeds future Drive versions or Fold destinations.
  2. **Pinned location bindings (`DeliverableBinding`)**: subsequent immutable references attached to an existing `DeliverableId` as each stage commits — Drive `(drive_id, version, normalized_path)`, Fold target, Thread Attachment ID, Outside Version, and Work Queue Delivery reference. SHA-256 digests verify byte integrity and never serve as standalone identity across authorization boundaries.
  3. **`ConfirmedResult`**: `(message_id, confirmed_by, deliverables: Vec<DeliverableId>)`, preserving confirmed intermediate results produced while a producer Task is still running and allowing one Message to carry independently taintable outputs.
  4. **`ConsumedInput` and acyclic derivation edges**: `(consumer_attempt_id, inputs: Vec<DeliverableId>)` collected from both `Task Plan` dependencies and `Work Queue` journal edges (`ItemSourceLink`, `PendingCrossQueue`, `Back Pass`). Derivation edges may reference **only already-produced immutable `DeliverableId` outputs**, guaranteeing an acyclic historical DAG even for intermediate outputs within one attempt or Back Passes revisiting a logical Task.
- **Strict Taint triggers to avoid stalls.** `Task Settlement` is never mutated. Confirmed `Deliverable Taint` is created _only_ by explicit or objective invalidation:

  | Event                                                          | Action                                                                                            |
  | -------------------------------------------------------------- | ------------------------------------------------------------------------------------------------- |
  | Downstream agent `report_invalid_input`                        | `Taint Dispute` (non-blocking; wakes Conductor only)                                              |
  | Conductor confirms a `Taint Dispute`                           | Confirmed `Deliverable Taint` on specified `DeliverableId` only                                   |
  | Ordinary Conductor `Replace` (re-planning / splitting)         | Keeps existing confirmed deliverables valid (no taint)                                            |
  | Conductor `Replace` with explicit `invalidate_deliverables`    | Confirmed `Deliverable Taint` on specified `DeliverableId`s only                                  |
  | Human `Correction Request`                                     | Confirmed `Deliverable Taint` on deliverables bound to specified `(drive_id, version, path)` only |
  | Confirmed `Consumer Receipt` digest mismatch                   | Invalidates the affected delivery / `DeliverableId` only                                          |
  | Transient missing permission, silent Node, pending publication | `Unverifiable` (ADR 0212); recheck later, **never creates taint**                                 |

- **Non-destructive propagation and scoped `TaintWaiver`.** Confirmed taint never auto-cancels running downstream Tasks; it holds unstarted downstream dispatches and unstarted Work Queue items, blocks reuse of tainted outputs and parent completion, marks already-finished downstream Tasks as tainted in `Task Plan` / Graph View / Card, and wakes the Conductor.
- **Scoped `TaintWaiver`.** A waiver binds `(taint_source_event_id, target_task_or_parent, operation_kind, pinned_input_deliverable_id, reason)` so redeliveries of the same event cannot regenerate a new taint ID, a changed input version is not silently covered, and waiving one taint never hides another. Conductor/UI may approve multiple affected targets in one action while persisting per-target bound waivers.
- **Correction Requests on already-closed Roots (#1510, ADR 0173).** A `Correction Request` targeting a deliverable of an already-closed Goal-Met Root marks the closed Root's Card and Reports without auto-reopening the Thread. Because closed Threads reject ordinary writes, Correction Requests against a closed Root enter through a dedicated correction-task entry point referencing the original `DeliverableId` (not requiring writes to the closed Thread or a Completion Message ID alone).

### 4. Deadlock-free `Pilot Gate` and consumer-authority verification (#1849, #1846)

- **Avoid the wave-manifest deadlock.** If a Conductor submits 948 items in one wave, gating items 2..948 on a `Consumer Receipt` that waits for a wave manifest deadlocks because the wave manifest waits for all 948 items to end. Therefore:
  - Wave admission remains atomic under ADR 0215; `Pilot Gate` controls bulk _dispatch_.
  - Pilot items and the consumer work required to verify them always pass the gate.
  - Consumer verification operates on individual `Work Queue Delivery` records (ADR 0212), never waiting for the full wave manifest.
  - Waiting for verification does not occupy an Item execution slot.
  - Pilot completion or failure emits an explicit progress event that wakes the Conductor (overriding ADR 0215's silent ordinary-item completion).
- **Consumer-authority verification and bounded progress for every outcome.** Verification runs `OutsideTx` (PR #2035 / ADR 0234) under the **intended consumer's authority** (never host-admin BlobStore reads), then commits in a short transaction after re-checking current state. Outcomes distinguish `Verified`, `RepairableFailure`, `Unverifiable` (ADR 0212), and `ExplicitWaiver`:
  - `RepairableFailure` runs a bounded number of repair attempts before transitioning to an explicit Intervention via `WaitResolver` (#2017).
  - `Unverifiable` (missing permission, silent Node, pending publication) never creates taint, schedules re-evaluation on explicit triggers/backoff, and transitions to a bounded-deadline Intervention via `WaitResolver` if unverifiability persists so a queue cannot wait silently forever.
- **Unified queue admission and non-bypassable threshold.** `Pilot Gate`, `Breaker Hold` (PR #1862), and `WaitResolver` (PR #2049) derive from a **single queue admission evaluation** used uniformly across dispatch, readmission, Breaker resume, and cross-queue Pass. `BelowThreshold` is never persisted as permanent clearance (preventing repeated small waves from bypassing verification), and a `Consumer Receipt` binds `(producer, consumer, tools, destination, config_generation, deliverable_id, digest)` so changing any of them triggers re-verification.

### 5. Compile-time inconsistency detection (eliminate bypass APIs, bind transitions)

Rather than adding weak post-commit proof tokens that create circular dependencies with DB commits or fail across crate boundaries, compile-time guarantees eliminate bypass paths and bind transitions directly:

1. **Single-value terminal transition integrated into `#1934 RunSlot FSM` (PR #2039) and Queue FSM.** `aidash-domain` produces one combined `TerminalTransition` value carrying both the next terminal state and its `Task Settlement` payload (`SettlementOutcome`), and `aidash-application` exposes a single terminal persistence port that commits both together in one transaction alongside `unrecorded_calls` recovery. In PR 2 (when callers migrate onto the integrated FSM and port), direct public mutation of `Run.state`, `Task.status`, `ItemExecution.phase`, and direct external construction of `TerminalState` are removed so terminalizing without settlement fails to compile. Commit receipts remain post-commit signals for wake/event publication only.
2. **Subject-coupled `SettlementOutcome`, nested `BoundaryFailure`, exhaustive boundary mappers, and `Error::Forbidden(ForbiddenReason)`.** Invalid Subject×Disposition pairs, invalid `(origin, code)` pairs, and reasonless `Error::Forbidden` fail to compile.
3. **`AuthorizedResume` bound to live resume-time state (#1621).** Past `Task Settlement` stores failure-time `RetryClass` and immutable `unrecorded_calls`; whether a retry is allowed _now_ is computed at resume time into `AuthorizedResume`, binding authorized requester/Tenant, target Task/Run/failed `AttemptId`, Task & Run revisions, current Goal, idempotent resume operation ID, external-effect safety (no unacknowledged `unrecorded_calls` plus ADR 0233 pre-dispatch safety — receipt absence alone is never sufficient), and re-checked budget/authority/resources. Same-Goal resume transitions through `RunSlot FSM` and resets the Task to `RUNNING` atomically; no resume path accepts a `CompletionMessage`.
4. **Scoped `PilotClearance` bound to queue state & configuration generation.** Bulk dispatch requires a live admission verdict bound to `(queue, config_generation, cumulative_scale, verified_consumer_receipt | explicit_waiver)`.
5. **Transaction-scoped taint verification.** Dispatch, reuse, and parent completion verify current `TaskPlan` lineage and bound `TaintWaiver`s _inside_ the short write transaction rather than accepting stale pre-computed tokens.
6. **Viewer-scoped projection inputs for `aidash-domain::reporting`.** Because a generic `aidash-domain` `Visible<T>` with a private constructor cannot be constructed by `server` across crate boundaries and cannot prevent mixing viewers, Placements, or authorization epochs, `server` / `aidash-application` enforces per-viewer authorization, Placement scope, Declared Effects, ADR 0133 silent-Node counts, and ADR 0221 read rechecks, projecting into viewer-scoped display DTOs passed to shared pure status-rollup functions in `aidash-domain::reporting`. Pure queue progress counts (`QueueProgress`, PR #1905) move to (or map cleanly into) `aidash-domain`, Kanban column precedence reuses existing `CardState::column`, and KGI/KPI Certification and Report Duties stay in #1868.

`scripts/static_checks.py` enforces what Rust's type system cannot see directly: raw SQL / ORM writes to terminal columns bypassing the single terminal port, `_ =>` wildcard arms in boundary error mappers, and `last_completion_message` retry lookups.

### 6. Scoped handling of #1342, #1344, and #1496 (no duplicate recovery paths)

- **#1342 (conducted notes near input limit)**: Do **not** add a new Thread Attachment spillover path (which introduces new crash windows, storage/retention rules, `attachment_copy` permission failures, and duplicate attachment creation). `input_ledger.rs` already switches oversized Team Messages to `reference_only` and `agent.rs` prompts `thread_read`; verify delivery, idempotent retry, and reference read-back end-to-end on the existing path first, adding only minimal fixes if a real gap reproduces.
- **#1344 (Conductor final file check after placement change)**: Do **not** add a second retry layer in Conductor. `pod/files.rs` already performs one ensure-and-retry on stale placement and `files.rs` returns recoverable `STALE_TASK_POD_READ` without hijacking another Task's Pod. Type the existing error as `BoundaryFailure::Placement(StaleGeneration)`, prefer immutable settled deliverable references for Conductor final checks, and verify end-to-end that the invocation leaves `STARTED` and the Conductor continues.
- **#1496 (early stop / unfinished reporting)**: Existing !1511 prompt/feedback/sizing fixes and #2074's evidence-gated retry budget cover the mechanism; #1496 closes only after verifying progress on the actual books workload, not on domain types alone.

### 7. Integration with active companion stacks and Stacked PR Plan

Ownership boundaries with active stacks:

- **PR #1915 (`RunCauses`)**: owns current Run wait/transient/terminal display state; `Task Settlement` owns append-only attempt history and shares `BoundaryFailure`.
- **PR #2039 (#1934 `RunSlot FSM`)**: owns Run terminal and resume transitions; #2075 embeds `Task Settlement` emission and same-Goal resume inside `RunSlot FSM`.
- **#2074 (Goal Judge FSM)**: owns `TerminalVerdict` and `EvidenceReceipt`; `Task Settlement` references committed verdicts rather than duplicating judge state.
- **PR #2032 (#2016 `LeasedSettlement` / Card Writer)**: owns leased external-effect recovery and Card Writer mediation; #2075 adheres to ADR 0233's pre-dispatch proof invariant.
- **PR #2035 (#2015 `OutsideTx`)**: consumer verification I/O runs `OutsideTx` with short write transactions.
- **PR #2047 / #2049 (#2017 `WaitResolver`) & PR #1862 (`BreakerHold`)**: unified under one queue admission decision with `Pilot Gate`.
- **PR #2071 (#2014 typed tool receipts)**: converted once at the authorized receipt boundary into `DeliverableBinding` / manifest entries.
- **PR #2055 (#1866 App API) & #1868 (Reports App)**: consume shared pure status rollups from `aidash-domain::reporting`; Reports-specific KGI/KPI semantics stay in #1868.

#### Stacked PR Plan

Each PR stacks cleanly on the previous PR branch so reviews and CI remain incremental and verifiable, while keeping workspace builds green at every layer:

1. **PR 0 (Docs base — `docs/issue-2075-settlement-design` → `develop/0.1.0`)**: ADR 0238, `CONTEXT.md` glossary updates, and Amendments to ADRs 0119, 0160, 0173, and 0196.
2. **PR 1 (`feat/issue-2075-pr1-domain-core` → PR 0 — standalone on `origin/develop/0.1.0` without breaking existing callers)**: New domain types in `aidash-domain` (`AttemptId`, Subject-coupled `SettlementOutcome`, nested `BoundaryFailure` with `RetryClass` and `UnknownProtocol`, generation-time `DeliverableId`, `DeliverableBinding`, `ConfirmedResult`, `ConsumedInput`, pure lineage/taint/waiver/pilot-admission transition rules), compile-fail tests for invalid construction of the **new** domain types (impossible Subject×Disposition, invalid origin×code, unvalidated DTO → proof conversion), and property tests (taint, waiver, replace, Back Pass, redelivery/retry discrimination).
3. **PR 2 (`feat/issue-2075-pr2-settlement-persistence` → PR 1 — prerequisite integration: PR #1915 `RunCauses`, PR #2039 `#1934 RunSlot FSM`, and Card Writer)**: Embed `TerminalTransition` into `RunSlot FSM` / Card Writer, migrate all callers and remove legacy bypass terminal-state APIs (adding compile-fail tests forbidding standalone terminal state construction/persistence and `scripts/static_checks.py` guards), add `settlement_records` migration atomic with !1915 `UNRECORDED` recovery and `invocation_id`, implement `AuthorizedResume` (#1621), Home-reconciled abandonments reflected in final answers (#1952), two-phase Federation `settlement_version = 3`, and `Error::Forbidden(ForbiddenReason)`.
4. **PR 3a (`feat/issue-2075-pr3a-deliverable-taint` → PR 2)**: `Deliverable Taint`, `Taint Dispute`, scoped `TaintWaiver`, Task Plan + Work Queue consumption lineage, explicit `invalidate_deliverables` on `Replace`, dedicated closed-Root Correction Request entry point, and Graph View / Card taint markers (#1510).
5. **PR 3b (`feat/issue-2075-pr3b-pilot-gate-handoffs` → PR 3a — integrates PR #1862 & PR #2049)**: Consumer-authority `OutsideTx` verification, deadlock-free `Pilot Gate` on individual Deliveries (with bounded `Unverifiable` Intervention), unified Queue admission (`Pilot Gate` + `Breaker Hold` + `WaitResolver`), and typed error + E2E verification of existing #1342 / #1344 recovery paths (#1846, #1849, #1342, #1344).
6. **PR 4 (`feat/issue-2075-pr4-report-projection` → PR 3b — integrates PR #1905 & PR #2055)**: Shared pure status rollups in `aidash-domain::reporting`, Kanban `CardState::column` alignment, Conductor `task_plan_read` / wake summaries, and ADR 0227 App API wiring for #1868 Reports.

## Considered Options

- **Post-commit `SettlementProof` token for terminal transitions.** Rejected: circular dependency with DB commit, cross-crate private constructor mismatch, and redundant with `#1934 RunSlot FSM`; removing bypass APIs and returning a single combined transition value is strictly stronger.
- **Embedding Drive version or Fold destination in `DeliverableId`, or requiring verified `FoldedOutput` inside `Task Settlement`.** Rejected: requires future facts unknown at generation/settlement time (ADR 0180 Fold happens at parent's next Stint) and risks deadlocking child completion or fabricating verification.
- **Tainting all producer outputs on every Conductor `Replace` or on `Unverifiable` checks.** Rejected: breaks ordinary plan-improvement replacements and turns transient outages into permanent taint storms.
- **New Thread Attachment spillover for #1342 and second Conductor retry layer for #1344.** Rejected: duplicates existing `reference_only` (`input_ledger.rs`) and `pod/files.rs` recovery paths while introducing new crash windows and storage/permission edge cases.
- **Generic `aidash-domain::Visible<T>` wrapper.** Rejected: cannot be constructed exclusively by `server` across crate boundaries and cannot prevent cross-viewer or cross-Placement mixing.
- **Materialized `report_snapshots` DB table.** Rejected: hard to keep sound with per-actor visibility, ADR 0133 silent-Node counts, and ADR 0221 read rechecks.

## Consequences

- Breaking changes to terminal persistence, Run causes integration, retry APIs, `Error::Forbidden` call sites, and Federation `settlement_version = 3`, delivered incrementally across the six-PR stack above.
- PR 1 adds compile-fail tests for invalid construction of the new domain types and property tests for pure transition/lineage rules; PR 2 removes legacy terminal bypass APIs and adds bypass-prohibition compile-fail tests plus PostgreSQL contention and fault-injection tests for persistence and authorization invariants.
- Amends [ADR 0119](0119-a-second-final-answer-abandons-the-unassigned-tasks-a-run-created.md), [ADR 0160](0160-deliverables-live-in-node-drives.md), [ADR 0173](0173-a-thread-is-one-request-with-one-root-task-a-life-and-a-card.md), and [ADR 0196](0196-outside-failures-are-typed-not-flattened.md).
