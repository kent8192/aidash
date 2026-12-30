---
status: deprecated
---

# Run execution state machine, Interventions and Card progress ownership

Decided on 2026-12-19 in the #1934 grilling. Implements the Run and Card layers of [ADR 0226](../0226-aggregate-state-machines-own-transitions-and-runtimes-only-observe.md) and amends [ADR 0218](0218-subnode-journal-owns-stop-and-settle-effects.md) for human-stopped participants. Builds on [ADR 0010](../0010-staged-context-recovery.md), [ADR 0060](../0060-tenant-deletion-cancels-work-and-revokes-only-outward-grants.md), [ADR 0101](../0101-deployment-administrators-control-runs-only-by-content-free-safety-stop.md), [ADR 0118](../0118-a-person-can-decline-a-paused-call-and-the-run-goes-on-without-it.md), [ADR 0120](../0120-a-refusal-after-the-gate-pauses-only-when-a-person-on-the-runs-node-can-lift-it.md), [ADR 0125](../0125-compaction-offloads-to-the-context-journal-and-no-model-decides-what-is-kept.md), [ADR 0132](../0132-lifting-a-suspension-may-resume-the-work-it-paused.md), [ADR 0187](../0187-aidash-agents-call-external-harnesses-over-acp.md), [ADR 0193](0193-work-queues-separate-dynamic-parallelism-from-topology-and-agents.md), [ADR 0195](0195-a-waiting-conductor-wakes-only-for-its-tasks.md), [ADR 0213](0213-the-conductor-plans-how-work-moves-between-topologies.md), [ADR 0216](../0216-return-held-work-before-failing-a-team.md) and [ADR 0222](0222-a-card-s-team-state-has-one-writer.md).

## Decisions

### 1. Run execution state machine, persistence boundary and `WaitingState::Settle`

Model Run execution in `aidash-domain` as a single canonical `RunSlot` updated only by a pure `next(slot, event, now) -> RunTransition` function:

- `RunTransition` returns the updated `RunSlot` together with explicit typed `RunEffects` (`lease: Keep | Release`, outage/retry clearing, control changes, Intervention creation/resolution, durable Card Writer handoff requests, and a typed `RunEventKind`).
- Persisted event names are formatted one-way from `RunEventKind`. `run_state/persistence.rs` and `store.rs` stop inspecting event-name strings to decide lease retention, retry clearing, `Current Wait` survival or control mutations. PR 1 introduces the shared typed Intervention judgment/persistence boundary without adding new event-name string switches; PR 2 folds it into `RunTransition`.
- **`WaitingState::Settle { request_id, resume }`** replaces `causes.current_wait.kind = "settle"` as an explicit variant of `RunState::Waiting` (keeping `RunPhase::Waiting` wire compatibility), so `causes.current_wait` becomes strictly derived. PR 2 must satisfy four cutover prerequisites together:
  1. Preserve the pre-settle state (`resume`) so Card Writer handback to a worker (`settle.rs`) can restore execution cleanly.
  2. Migrate any in-flight `settle_requests` (currently keyed by `run_id`) cleanly alongside the new variant and decoder support.
  3. Align `0310_run_causes_stints.sql` and `0301_stint_end_trigger.sql` so entering `WaitingState::Settle` obeys the intended Stint-end and Task Layer contract without spurious Layer transitions.
  4. Switch all four Settle gates (`activation/repositories/scheduling.rs`, `execution/services/input_ledger.rs`, `repositories/store.rs`, `repositories/settle.rs`) atomically in the same deployment.

### 2. Six orthogonal typed contracts instead of a single disposition enum

Derive six orthogonal typed judgments from canonical Run state so every consumer matches exhaustively on the exact question it owns:

| Contract                | Question answered                                                                                                                                                                                                                   |
| ----------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Execution lifecycle     | Active, ending (Settle Wait / Failure Delivery / Cancel requested) or terminal                                                                                                                                                      |
| Scheduling              | Who can run next and under what trigger (worker now, timer/outage deadline, activation condition, Card Writer, none)                                                                                                                |
| Input admission         | Accept, defer or refuse new `RunInput` (preserving ADR 0118: locally paused Runs accept messages)                                                                                                                                   |
| Progress / intervention | Whether an active automatic recovery condition currently holds, or which resolvers can act (not mutually exclusive: e.g. Authority Pause may allow both a person to change policy/decline and a Conductor to consider reassignment) |
| Settlement              | Whether a `Terminal Cause` is fixed and held work awaits Settle or Failure Delivery                                                                                                                                                 |
| Handoff readiness       | Whether the current writer can be safely replaced or migrated (evaluated together with external Operation and authority facts)                                                                                                      |

### 3. Preserve `PAUSED` contracts and classify Interventions by active recovery condition

Do **not** convert system pauses such as `ContextUnreducible` into automatic `FailureDelivery` (rejecting the temporary verification patch `41fccec0e6` as a permanent fix), and do **not** repurpose `TaskStatus::Blocked` for Run pauses (`TaskStatus::Blocked` already triggers failure and handoff-completion predicates in `entities.rs` and `agent.rs`).

Separate **origin** (`ControlSource`: system / tenant / deployment administrator) from **protection and resolution policy** (for example, a Budget Hard Limit stop may be written with `ControlSource::System` yet still requires human/budget authority to lift).

Classify every non-terminal state by **whether an active automatic recovery condition currently holds**, never by state name alone:

- **`ContextUnreducible`, `Repeat Pause`, `MediaRoute`, `SummaryAllowanceExhausted`, `Authority Pause`, 24-hour `Outage Wait` exhaustion**: keep `PAUSED`, record a durable Intervention naming eligible resolvers (preserving existing manual recompaction and Decline affordances).
- **`ExternalAgentAllowance { resets_at: None }`**: record an Intervention immediately upon entry (resolver: a person able to send input, plus the Conductor for conducted child Runs). `resets_at: Some(t)` remains a bounded automatic wait until `t`.
- **`AccountSuspended` and `IdentityStatusUnavailable` (aligning with ADR 0132)**: do **not** exempt unconditionally as auto-recovering. Under ADR 0132, `resume_paused_work` is disabled by default on account restore and requires explicit opt-in plus matching epoch and authority recheck, while `IdentityStatusUnavailable` can transition into permanent Identity Disablement. Only a Run whose current recovery condition is actively scheduled/eligible counts as auto-recovering; otherwise it opens an Intervention.
- **Manual Pause, Safety Stop (ADR 0101), Budget stop**: record human/operator-protected Interventions.
- **Tenant Deletion (aligning with ADR 0060)**: explicitly **excluded** from `run_interventions`. Under ADR 0060 (PR #351 amendment), Tenant Deletion owns progress responsibility during the grace period (physically `PAUSED`, cancelled on restore without resuming). Replace `tenant_deletions.rs`'s check on `causes.current_wait.detail` with a typed deletion marker so `RunCauses` remains purely diagnostic. Bulk deletion does not walk `card_heads`; deleted-Tenant Interventions cannot be delivered or acted on; restore-time cancellation expires open Interventions.

### 4. Conductor authority over paused child Runs and ADR 0218 stop-path amendment (PR 1 requirement)

Preserve ADR 0101 and ADR 0213 ("human stop commands and revocations take precedence in every mode") while allowing Conductors to recover stalled teams. Because `conductor/stops.rs`, `topology/journal.rs`, `conductor/journal/effects.rs`, `conductor/journal/reconcile.rs` and `conductor/teams.rs` all currently cancel `PAUSED` Runs, **this explicitly amends ADR 0218 and applies in PR 1**:

- **System-caused recoverable pauses** (`ContextUnreducible`, `Repeat Pause`, `Authority Pause`, `MediaRoute`, 24h Outage exhaustion, `ExternalAgentAllowance { resets_at: None }`): the Conductor may stop, replace or safely migrate the member via `team_stop` / `task_plan_apply` once handoff safety holds.
- **No `member_resume` tool**: Resume remains a human Run Control action; the Conductor recovers stalled members by stopping, replacing or migrating them.
- **Protected stops (human manual Pause, Deployment Administrator Safety Stop, Budget Hard Limit stop)**:
  - **Conductor-initiated stops (`team_stop`, `task_plan_apply` Stop, Topology member removal) and `Stop::Orphaned` (ADR 0216)** must not cancel or migrate around protected Runs.
  - Extend ADR 0218's Subnode Journal state to distinguish a participant _awaiting human decision_ from one _cancelled awaiting `RunEnded`_. For protected participants, preserve the Run, its Participant Task, its held work and its unanswered Asks, keeping the entry in `Stopping` and listing the protected Run in `unended_runs`.
  - Re-verify the latest stop/pause protection at **effect execution (`effects.rs`) and reconcile (`reconcile.rs`) time**, so a Safety Stop or manual Pause placed after a team stop is recorded cannot be overwritten by a stale queued `CancelRun`.
  - If the human later **resumes** a protected Run while a team stop is still pending, the pending team stop re-evaluates and cancels/settles the Run cleanly.
  - **Human cancellation of the parent Run / Card itself** may cancel same-Tenant manual pauses on child Runs, while still protecting Deployment Administrator Safety Stops (ADR 0101).
  - **A Safety Stop cancellation of the creating Run** cancels every open member Run of its Subnodes, whoever or whatever paused it (#2729). No pause outranks a Safety Stop, and ADR 0110 lets it reach the Subnodes.

### 5. Intervention persistence, ordering, visibility, lock invariants and Card Writer handoff

Core ownership principle: **the Run commits the fact that an Intervention opened or resolved; the Card Writer commits the team-level consequences. Neither mutates the other's mutable state.**

- **Run-owned source of truth (`run_interventions`)**: Opened and closed solely in the transaction that commits the Run's transition (covering root Runs, direct Threads, Duties and conducted child Runs uniformly).
  - At most **one active Intervention per Run** at a time. When a higher-priority authority supersedes an existing active Intervention (for example, a Deployment Administrator Safety Stop applied to a Run already in a System Pause), the Run transition atomically supersedes the prior Intervention and opens the new one at `generation + 1`.
  - Carries immutable `intervention_id`, `(tenant, run_id)`, strictly monotonic per-Run `generation` (never reusing `control_revision` or `CURRENT_TIMESTAMP`), typed state (`open`/`resolved`/`superseded`), `kind`, `origin`, protection policy, eligible resolvers and safe/private detail fields.
  - Allowed FKs only: `(tenant, run_id) -> task_executions(tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT` and `tenant -> tenants(name)`. Direct FKs to `tasks`, `threads`, `card_heads` or Conductor Runs are forbidden.
  - Card-side delivery facts (`delivered_at`, `notified_conductor`, `hold_applied`) are never written to `run_interventions`.
  - Both `run_interventions` and `card_intervention_requests` enforce `ENABLE` and `FORCE ROW LEVEL SECURITY` and register as `TenantOwned` (with Run-based node classification) so `tenant_purge` orders deletion without FK cycles.
- **Append-only worker handoff (`card_intervention_requests`)**: Separate from `settle_requests` and `card_effects`, reusing Card Writer's wake, `card_heads` lock, 5-second sweep (extended in PR 1) and retry infrastructure.
  - Workers only `INSERT` (never `UPDATE`/`DELETE`), with uniqueness on `(tenant, intervention_id, generation, change_kind)`—never a Card-keyed uniqueness constraint or shared dirty-row UPSERT.
  - `card_id` is stored as a routing hint (nullable for remote Runs; re-validated by Card Writer on delivery) with no FK to `card_heads`.
  - **Out-of-order and refusal invariants**:
    - Within the same `(run_id, generation)`, resolution/supersession (`resolved`/`superseded`) dominates a late-arriving `open` request; Card Writer tracks the highest applied generation and terminal flag per Run so late `open` never revives a closed Intervention and old `resolve` never clears a newer generation.
    - Before notifying, Card Writer checks the current `run_interventions` row via non-locking MVCC `SELECT`; if already resolved/superseded, it records obsolescence instead of sending a stale wake.
    - If the recipient Conductor Run is closing or `input_ledger` refuses admission due to capacity, Card Writer retains undelivered responsibility for retry or handover to a successor Conductor without dropping the Intervention; successful admission commits `run_inputs` and the Card-side receipt atomically.
  - In-process Card Writer wake requests coalesce per Card, and Card Writer batches notices so 50 simultaneous Interventions do not exhaust connections or wake the Conductor 50 times.
- **Content-free disclosure boundary**: Align with #1848 (`RunCauses`) and ADR 0101 / 0118. Lists, Kanban, other Nodes and callers without `run.read` receive only `intervention_id`, `kind`, `origin`, protection policy and eligible resolver kinds; Run-specific `detail` is restricted to callers authorized for `run.read`.
- **Lock-ordering invariants (extending ADR 0222)**:
  - **I-1 (Owner)**: Only a transaction authorized to commit the Run's transition opens or closes `run_interventions`.
  - **I-2 (Run -> Card handoff)**: `authority/execution checks -> target Run -> target run_intervention -> INSERT card_intervention_requests -> Event publication`. Workers never lock `card_heads`, `tasks`, the Conductor Run or recipient `run_inbox_heads` for an Intervention.
  - **I-3 (Card Writer)**: `authority boundary -> card_heads (ID order if multiple) -> required Thread guard -> request row -> Card-side state/Journal/receipt -> required run_inbox_heads -> Event publication`. Card Writer reads `run_interventions` and the source Run via non-locking MVCC `SELECT` and never mutates the source Run in the delivery transaction.
  - **I-4 (Reverse action)**: If policy requires stopping a Run, emit a Stop effect or separate durable command rather than re-entering source Run Control while holding inbox or Intervention locks.
  - **I-5 (`run_inbox_heads` leaf rule)**: `run_inbox_heads` remains a leaf lock, including FK `KEY SHARE` locks (`RunInput -> task_executions`); acquire recipient FK parent protection before `run_inbox_heads` or roll back and retry on conflict with `FOR UPDATE` holders (Decline / Activation claim).
  - **I-6 (Event publication)**: Complete all decisions, FK parent protection and receipts before taking the ADR 0220 event sequence lock.
  - **I-7 (Retries)**: Treat `55P03`, `40P01` and Journal sequence conflicts as transient retries from the original intent, reconciling uncertain commits via request identity and Card-side receipts.
- **Card close**: Card close does not lock or close Run-side `run_interventions`; Card Writer marks pending handoffs for a closed Card obsolete and cleans up only Card-side holds and receipts.
- **Conductor wake and non-infinite re-wait (aligning with ADR 0195 and ADR 0213)**:
  - Distinguish three states: (1) _Intervention open_, (2) _`team-notice:` delivered by Card Writer_, and (3) _observed by the current Conductor_ via its `run_inputs` read cursor (`observed_input_seq`).
  - Card Writer delivers one `team-notice:` per new Intervention (coalesced across bursts) and never re-sends for the same Intervention. If the Conductor reads the notice, delegates to a person, and re-enters `team_wait` (either via turn-end auto-wait or tool-result wait), `observed_input_seq` is past the notice so the Conductor does **not** wake again on the same unresolved Intervention.
  - When a Conductor is replaced by a successor Run, Card Writer delivers one summary of currently open Interventions to the new Conductor.
- **Task Plan, Kanban and retention separation**:
  - `task_plan_read` surfaces visibility-filtered Interventions for **both** persistent team/Node members (`member_details`) **and** Work Queue internal Participant Tasks (`work_queues.rs`).
  - Decouple `waits_on_person` used by `thread_retention.rs` (30-day auto-close of idle failed Root Threads) from the Kanban column projection. Kanban reads `run_interventions` via non-locking MVCC queries (updating both candidate SQL and final column classification) and preserves `Ended > Your Turn > Stuck > Planning > Doing` precedence:
    - **Your Turn**: the viewer has an actionable decision or control (unanswered Human Request / Approval, or an Intervention the viewer can act on that blocks progress).
    - **Stuck**: the Card has **no independently progressable work**—Root failed or in Intervention, or every remaining live participant/waiter (including a `WAITING / ACTIVE` Conductor) transitively depends on unresolved Interventions.
    - **Doing**: independent work or active automatic recovery is still progressing; partial child Interventions appear as a Card badge/count rather than marking a large parallel Card `Stuck`.
- **Non-cyclic `WaitGraph` checks**: Extend `topology/team/deadlock.rs` / `work_queues/deadlock.rs` so graph nodes carry their progress owner. Evaluate on significant Card Writer transitions (Intervention enter/clear, Stop, Settle) and during the 30-second reconcile sweep (never on routine steps or heartbeats) to surface any non-cyclic wait whose terminal node has no resolver.

### 6. Subnode Journal outer edges (PR 4 and PR 6)

- **Work Queue Slot parking, re-admission gating and Intervention queue hold (PR 4)**:
  - Do not unconditionally release a concurrency slot when an Item Run pauses. Park the item (`awaiting_correction`-style, without closing its wave) and return the slot **only** when four safety invariants hold: (1) the Attempt is uniquely identified, (2) the previous writer cannot write (lease released, pause committed), (3) external side effects are settled or fenced against replay, and (4) resuming or re-dispatching cannot double-count the Attempt. Otherwise keep the slot occupied and surface the Intervention.
  - **Resume vs re-admission gating**: separate human _Resume authorization_ from _worker Activation_. A Run whose slot was returned stays ineligible for Activation until Work Queue re-admission (`Readmitted` in `journal/queues.rs`) grants a slot, preventing concurrency-limit overshoot when another item occupies the slot.
  - **Separate Intervention queue hold from existing circuit breaker**: do **not** feed system Interventions into the existing failure circuit breaker (`topology/work_queue.rs`, which cancels pending items on initial logical failures and per ADR 0193:28 excludes ACP allowance exhaustion). Add a separate Intervention queue hold that pauses new dispatches (without cancelling pending items) when consecutive items enter system Interventions; exact threshold tuning is finalized in PR 4.
- **Shared Expert (`expert.rs`) and Collector Outbox (`outbox.rs`) (PR 4)**: Do not classify `PAUSED` as terminal (`run_is_terminal` / `BLOCKER_ENDED`). Keep open Asks intact without re-delivering on Pause, separate input admission from processing progress, and notify the Conductor once when an Expert or Collector enters an Intervention.
- **Scoped ACP `SharedOutageHold` / `HoldReleased` (PR 4)**: Remove the Completion-string heuristic in `work_queues.rs`. Drive `SharedOutageHold` from typed `ExternalAgentAllowance` transitions, and scope `Change::HoldReleased` to the specific dependency scope, Item, Attempt and generation (preserving ADR 0187's reset-or-new-Task-input continuation semantics rather than blindly resetting all `WaitingOutage` items in the queue).
- **Topology Migration split**:
  - **PR 4 (local-only)**: replace the blanket `source.control != RunControl::Active` refusal in `migration.rs` with typed `Handoff readiness` checks (preserving lease, allowed waiting state and external-side-effect fences). System-caused pauses meeting safety invariants may migrate locally; human pauses and Safety Stops remain refused.
  - **PR 6 (remote)**: connect `migration/nodes.rs` stop-confirmation, preparation and recovery under ADR 0213 once remote control/Intervention synchronization lands.

## Considered Options

- **Auto-failing conducted child Runs on `ContextUnreducible` (as in `41fccec0e6`).** Rejected as a permanent policy: violates `docs/protocol.md` / ADR 0010 / ADR 0125, can cascade via ADR 0216 Orphaned Work into stopping healthy siblings, and repeats the same failure under Work Queue retries.
- **Single 5-variant `RunDisposition` enum.** Rejected: conflates orthogonal axes (admission vs progress vs settlement) and cannot represent Interventions with multiple concurrent resolvers (e.g. Authority Pause).
- **Writing `TaskStatus::Blocked` on every child Run pause.** Rejected: existing failure, handoff-completion, `can_transition` and trigger-lock rules treat `Blocked` too strongly and reintroduce Thread/Conductor lock contention.
- **Global cross-type FIFO across Settle, Stop and Intervention in Card Writer.** Rejected: contradicts existing separate loops in `settle.rs`, risks starving Settle behind undeliverable notices, and conflicts with independent parallel worker commits.
- **Feeding system Interventions into the existing failure circuit breaker.** Rejected: the existing breaker cancels pending items and treats them as logical failures, violating the decision to keep `PAUSED` non-fatal and ADR 0193:28.

## Consequences

- PR 1 closes #1934 and its sibling blind spots (Repeat Pause #1844, Authority Pause, MediaRoute, Budget stop, 24h Outage exhaustion, `ExternalAgentAllowance { resets_at: None }`, non-auto-resuming `AccountSuspended`) without breaking `PAUSED` contracts or waiting for PR 2–6.
- ADR 0218's `State::finished()` and `is_stop_settled()` reflect protected participants awaiting human decision separately from cancelled participants awaiting `RunEnded`.
- Lock-ordering invariants I-1 through I-7 become testable PostgreSQL contention requirements and `scripts/static_checks.py` guards.
