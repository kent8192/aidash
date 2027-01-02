---
status: accepted
---

# Every suspended Run and non-terminal wait carries a typed resolver

Decided on 2026-12-20 in the #2017 grilling. Builds on [ADR 0226](0226-aggregate-state-machines-own-transitions-and-runtimes-only-observe.md), [ADR 0227](deprecated/0227-run-execution-state-machine-interventions-and-card-progress-ownership.md) and [ADR 0228](0228-side-effect-approval-outage-and-distributed-protocol-state-machines.md).

In the #1934 stall, a conducted child Run paused with no actionable `human_requests` row, no Intervention and no wake signal to its waiting Conductor. Even with Run-owned Interventions in place (PR #1999) and the Run FSM core underway (ADR 0227), keeping `RunControl::Paused`, `active_intervention`, `tenant_deletion`, `WaitingState::ExternalAgentAllowance { resets_at: None }` and `RecoveryState::placement` as loose orthogonal fields still left resolver-less suspended states representable in domain code and allowed persistence callers to drop Card Writer wakes or gate on diagnostic `causes` strings.

## Decisions

### 1. Make resolver-less suspended Run states unrepresentable via `RunControlState` and `WaitResolver`

Keep `RunState` and `RunControl` orthogonal so pausing preserves any underlying `WaitingState` for clean `Resume`, while tightening the domain types in `aidash-domain::run_state::resolver`:

- **`RunControlState`** replaces loose `(RunControl, Option<PauseOwner>)` combinations: `Active`, `Paused(PauseOwner)`, `Cancelled`. `Paused` cannot be constructed without a typed `PauseOwner` (`Intervention(intervention::Kind)`, `IdentityAutoRecovery(IdentityRefresh | AccountRecovery)`, or `TenantDeletion { deletion_id }`).
- **`WaitingState::ExternalAgentAllowance`** preserves wire-compatible `resets_at: Option<DateTime<Utc>>` while projecting through `AllowanceWait::Until(DateTime<Utc>) | AwaitingIntervention`, mapping `None` directly to `WaitResolver::Intervention`.
- **Concrete ADR 0226–0228 `WaitResolver` variants** map 1-to-1 to durable resolution mechanisms without overloading `human_requests` (ADR 0228 §1.6) or locking `card_heads` during worker commits (ADR 0227 §5 I-2):
  - `Timer { wake_at, kind }` (`Outage`, `Timer`, `FailureDelivery`, `ExternalAgentAllowance`, `Retry`, `PlacementCapacity`)
  - `HumanRequest { request_id, answer_by, kind }` (`Question`, `Reconciliation`, `HomeApproval`)
  - `CapabilityApproval { approval_id }`
  - `Operation { operation_id, wake_at }`
  - `ActivationWatch { wake_at, kind }` (`TaskWait { cursor, team_wait }`, `Dependencies`)
  - `CardSettle { request_id }`
  - `Intervention { kind }` (conducted child Runs additionally emit `card_intervention_requests` atomically)
  - `IdentityAutoRecovery(IdentityRefresh | AccountRecovery)`
  - `TenantDeletion { deletion_id }`
- **Total partition (`RunActivity`)**: Every Run partitions exhaustively into `Runnable | Suspended(WaitResolver) | Terminal(RunPhase)`, covering `Paused`, all `WaitingState` variants, `recovery.placement` capacity waits and `recovery.retry` backoff waits. When states overlap, the blocking progress owner wins in the order: `Terminal > CardSettle > TenantDeletion > Paused > Cancelled (runnable) > FailureDelivery > WaitingState > PlacementCapacity > Retry > Runnable`.

`RunActivity` names the primary progress owner. Activation computes the scheduling deadline separately as `max(wait, retry, placement)` over applicable deadlines. A cancelled Run can deliver failure immediately regardless of its timer. Pause still takes precedence over the failure timer. Terminal saves need no owner even when a concurrent Pause left the control column set.

### 2. Atomic persistence, post-commit wake enforcement and diagnostic-string ban

- **Same-transaction trigger verification**: `save_run_fenced` derives the saved Run's `RunActivity` and verifies in the same transaction that every local backing trigger exists (`human_requests` for local `Question`/`Reconciliation`, `core_records` for `CapabilityApproval`, `core_operations` for `Operation`, open `run_interventions` for `Intervention`, `settle_requests` for `CardSettle`, active `tenant_deletions` for `TenantDeletion`). Remote Home-owned requests (`HomeApproval` and remote `HumanRequest`) are validated by their remote/deadline contract rather than local tables.
- **`#[must_use]` post-commit Card Writer wakes**: `interventions::transition` returns a `#[must_use]` `PostCommitWakes` handle so control-plane and worker commits (`save_run`, `control_one_in_as`, `scope_egress`, `dashboard_execution_origins`) cannot silently discard Card Writer wake notifications.
- **No diagnostic `causes` gates & monotonic `control_revision`**: Remove `causes->'current_wait'->>'detail'` gating in `scope_egress/accounting.rs`, increment `control_revision` in `dashboard_execution_origins.rs::pause_local_retirement`, and enforce both rules in `scripts/static_checks.py`.

A pause preserves the underlying continuation. Save and Resume verify local human requests, operations and capability approvals even beneath a pause. An approval must match the Run, Tenant and approval kind. A decision already recorded still satisfies this check. Resume opens the Intervention for an undated allowance in the same transaction. Only open Interventions of the expected kind and non-failed Settle Requests qualify. An unrestored Tenant Deletion takes priority over an older Intervention. Identity refresh requires an enabled refresher and an origin linked to an enabled identity. Account suspension alone grants no automatic recovery.

The Egress Gateway records `pending.recovery.egress_budget_paused` with the budget stop in one transaction. Worker saves preserve this control-owned flag and Resume clears it. An absent flag means false. A single snapshot checks both PAUSED and the flag so a model budget pause can still allow background traffic. After commit the gateway signals Run control and leaves durable Card requests to the sweep. For this transition `aidash_egress` reads only `id, tenant, duty_id, parent_id, thread_id, node_handoff_card_id` on `tasks`, can select, insert and update `run_interventions`, and can only insert into `card_intervention_requests`. It cannot run the Card Writer.

### 3. Cross-aggregate liveness sweep (stacked PRs)

Apply the same typed-resolver invariant across the remaining non-terminal wait surfaces in stacked PRs on top of PR #1999:

1. **Run `WaitResolver` & ADR 0231 (PR A)**: Domain types, atomic verification, `PostCommitWakes`, static checks and Layer 1 model-check properties. When PR 2 (`refactor/issue-1934-run-execution-state-machine`) integrates with this branch, `RunSlot` adopts `RunControlState` directly and closes `apply_step_saved`'s silent pause branch.
2. **WaitGraph non-cyclic liveness (PR B)**: Add per-node `ProgressOwner` to `topology/team/deadlock.rs` to detect non-cyclic unresolvable wait chains (including `Stopping` Subnodes awaiting protected Runs).
3. **Work Queue wait resolvers (PR C)**: Derive total `ItemWaitResolver` and `ParticipantWaitResolver` contracts over `QueueItemRecord`, `ItemExecution` and `ItemParticipant` with serde-compatible wait metadata and liveness tests.
4. **Remote Execution (PR D1)** exposes content-free `WaitResolverSummary` on remote projections.
5. **Execution Pod (PR D2)** adds total `Pod::wait_resolver()` and lifecycle tests.
6. **Topology Migration (PR D3)** types migration participant waits and recovery.
7. **Federation 2PC (PR D4)** types `ParticipantPhase` and coordination resolvers.

Full #2017 closure requires the seven changes above and PR 2 (`refactor/issue-1934-run-execution-state-machine`) integrating `RunControlState` onto `RunSlot`. PR A alone checks the persistence boundary.

### 4. Silent-stall audit across aggregates

| Surface                                         | Progress obligation to verify                                              | ADR 0226 phase |
| ----------------------------------------------- | -------------------------------------------------------------------------- | -------------- |
| Activation                                      | Reclaim a due obligation after a missed wake                               | 3              |
| Failure Delivery                                | Settle or retry delivery, including immediate cancellation                 | 3              |
| Shared Expert / Collector Outbox                | Return the slot and retry unacknowledged delivery                          | 4              |
| Prepared command                                | Reconcile preparation with execution or durable refusal                    | 5              |
| Invocation                                      | Deliver the result or reconcile an interrupted call                        | 5              |
| Shared Outage                                   | Schedule the next probe and wake attached Runs                             | 5              |
| Generation / Duty                               | Recover dispatch and record delivery receipts                              | 6              |
| Node / Tenant Deletion                          | Restore or finish deletion after the grace period                          | 6              |
| Live Preview / OAuth / tus / Knowledge / Drives | Recover interrupted preview, refresh, assembly, indexing and transfer work | 6              |

## Considered Options

- **Absorb `Paused` into `RunState::Paused { resume: Box<RunState>, resolver }`.** Rejected: introduces nested `Paused(Waiting(...))` shapes that conflict with the two-column `task_executions.(phase, control)` schema, SQL Stint triggers and independent `control_revision` fences.
- **Coarse 4-variant abstract `WaitResolver` (`Timer`, `HumanRequest`, `Intervention`, `Subscription`).** Rejected: forces persistence appliers to re-dispatch by table kind inside `Subscription`, losing compile-time verification of `core_records` vs `human_requests` vs `core_operations`.
- **Add `ParentCardWake(CardId)` as a primary Run resolver.** Rejected: conflicts with ADR 0227 §5 (I-2), where `card_id` is a mutable routing hint rather than an ownership key and workers must not lock `card_heads`; conducted child notification remains an atomic `card_intervention_requests` obligation of `Intervention`.

## Consequences

- Any future pause or wait path that fails to provide a typed owner or backing trigger fails at compile time, at transaction commit time, or in Layer 1 / `static_checks.py` CI checks.
- Every suspended Run, Work Queue item, Execution Pod and multi-Node protocol participant exposes an explicit progress witness that Layer 1 model tests verify can advance or terminate.
