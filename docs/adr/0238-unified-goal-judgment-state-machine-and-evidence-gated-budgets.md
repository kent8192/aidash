---
status: accepted
---

# Unified Goal judgment state machine and evidence-gated budgets

Amended by [ADR 0274](0274-retire-mandatory-evidence-gates-and-add-bounded-delivery-follow-ups.md). Operation recovery replaces Evidence Wait. Judgment Hold covers only judge execution and settlement.

Decided on 2026-12-20 for [#2074](https://github.com/kent8192/aidash/issues/2074).
This amends [ADR 0161](0161-a-goal-judged-by-a-separate-model-replaces-the-completion-gate.md)
and [ADR 0211](deprecated/0211-evidence-for-a-work-queue-item.md). It targets the root
causes of #2065, #1563, #1504, #1507, #1509, #1593, and #1312 while preserving
the retry and Hold guarantees of #1706 and #1715.

This document is based on `origin/develop/0.1.0` (`acbf0ebfad`) and companion
stack PRs #1960, #1999, #2032, #2035, #2038, #2039, #2047, #2048, #2049, #2051,
#2060, #2071, #2073, #2077, and #2078. Final ADR numbering will be reconciled on
integration if companion PRs renumber ADRs 0231 through 0237.

## Context

Goal judgment currently splits lifecycle rules, retry state, evidence checks,
and budget resets across several crates.

- Standalone Task judgments send fresh Model Calls with no durable replay key
  (`crates/aidash-harness/src/agent/auxiliary.rs:50-53`), and Home and
  Federation deduplicate verdicts by Goal text instead of `goal_revision`
  (`server/src/apps/workspaces/repositories/goals.rs:151-164`,
  `crates/aidash-domain/src/identity/commands.rs:52-58`,
  `server/src/apps/federation/remote/services/runtime.rs:1410-1414`). A crash
  between provider response and verdict persistence can double-charge or apply
  a stale verdict after Goal edits from A to B and back to A (#1563).
- Evidence collectors query only `drive_jobs` rows in `failed` or `finished`
  state (`server/src/apps/drives/jobs.rs:1128-1155`,
  `server/src/apps/execution/repositories/goal_evidence.rs:229-250`). Active
  checkpoints, Pod teardowns, and in-flight publications can trigger false
  `not_yet` verdicts or premature Judgment Holds (#2065).
- Work Queue judge inputs do not carry a typed boundary distinguishing shared
  queue criteria from item-specific overrides, so a judge can penalize one item
  for missing sibling deliverables (#1504).
- Any tool call or provider activity resets `consecutive_not_yet`
  (`crates/aidash-harness/src/agent.rs:3273`), letting stalled work loop past
  the intended cap (#1507).
- Handoff retries lack a work-lineage budget matching
  [ADR 0213](deprecated/0213-the-conductor-plans-how-work-moves-between-topologies.md)
  (`docs/adr/0213-the-conductor-plans-how-work-moves-between-topologies.md:182`),
  and hitting a retry limit does not reliably commit refusal and a human wait
  together (#1509).
- Participant image-reading capability checks do not run across every
  resolution and replacement path (#1593), and `goal_propose` relies on the
  shared JSON Schema fallback at
  `crates/aidash-application/src/tools/arguments.rs:41-43`, allowing empty
  references to produce approval cards on strict provider paths (#1312).

## Decision

### 1. Two-layer orthogonal composition and idempotent settlement

Separate logical judgment transitions from physical dispatch, billing, and
aggregate-specific recovery.

In `aidash-domain::goal`, a pure `GoalJudgmentMachine` owns only the logical
judgment lifecycle and the set of permitted next transitions. It stores no
`apply_failures` or `max_apply_retries`, runs no outage scheduler, and creates
no concrete `HumanRequest` or `RunIntervention`. It returns logical decisions
to the owning aggregate, which is the Run FSM, the Subnode Journal, or the Card
Writer. For a Work Queue Item, `Settled(Met)` authorizes entry to Fold
(`AwaitingFold`). Item completion still commits only after Fold succeeds under
[ADR 0209](deprecated/0209-each-work-queue-item-runs-its-own-internal-topology.md).

For Work Queues, each durable concern has one owner, aligned with ADR 0233
(PR #2078).

| Persistent concern                                                                           | Single source of truth                        |
| -------------------------------------------------------------------------------------------- | --------------------------------------------- |
| Dispatch authorization, physical attempts, short database retries, and long delivery retries | ADR 0233 (`LeasedSettlement`, PR #2078)       |
| Parsed verdict, billed result, and consumed physical attempt state                           | `SubnodeOperationReceipt`                     |
| Obligation to deliver an unapplied verdict                                                   | `card_judge_requests`                         |
| Business adoption, discard, and correction count                                             | `Subnode Journal` written through Card Writer |
| Logically permitted next transition                                                          | `GoalJudgmentMachine`                         |

Do not add a competing `JudgeVerdictRecorded` Journal event. The logical
`VerdictRecorded` state is reconstructed deterministically from the receipt
and any pending `card_judge_requests` rows.

Both the Work Queue adapter and the Standalone Task adapter satisfy one shared
idempotent settlement contract.

1. Acquire durable pre-dispatch exclusivity so checking for an existing result
   and granting permission for a new dispatch have one winner under races.
2. Map physical settlement state onto six `SettlementObservation` variants.
   - `NotStarted` applies only when durable state proves that no attempt was
     dispatched.
   - `InFlightUnknown { attempt_index }` means dispatch was authorized or a
     crash happened between provider response and result storage. Automatic
     resend is forbidden. If the host cannot query or recover that same
     attempt, it emits an explicit Intervention (#1563).
   - `MalformedResponse { attempt_index, detail }` means an unparseable JSON
     response was confirmed and settled. When
     `attempt_index + 1 < max_parse_attempts`, the adapter runs one intentional
     parse retry under a new physical attempt index. At the limit, it handles
     the outcome as a judgment failure. This keeps intentional parse retries
     distinct from crash recovery under ADR 0233.
   - `VerdictRecorded { attempt_index, judgment, source, validity_fingerprint }`
     means a valid verdict is durable. Subsequent retries only apply that
     verdict and never issue another Model Call.
   - `ProviderFailure { attempt_index, kind, retryable }` carries a typed cause
     so the adapter selects retry eligibility and the existing outage or
     backoff transition.
   - `ContextOverflow { attempt_index }` reports that the prompt exceeded the
     judge model's context window.

For Standalone Tasks, replace the replay-key-free dispatch in
`crates/aidash-harness/src/agent/auxiliary.rs:50-53` with
`LogicalJudgmentKey { run_id, response_epoch, goal_revision, validity_fingerprint }`.
Check existing settlement before inference. After storing the parsed verdict,
retry only Home delivery and the Run transition. Propagate `goal_revision`
through Home verdict storage
(`server/src/apps/workspaces/repositories/goals.rs:151-164`), Federation
command identity (`crates/aidash-domain/src/identity/commands.rs:52-58`,
`server/src/apps/federation/remote/services/runtime.rs:1410-1414`), and final
completion adoption so editing a Goal from A to B and back to A never adopts an
earlier verdict.

### 2. Evidence Wait, six-state decision matrix, and Judgment Hold ownership

Goal judgment does not own a separate wait timer.

When a prerequisite is still settling, `Evidence Wait` persists only an
`EvidencePrerequisiteRef` naming the target Participant Task, Layer,
generation, file, or in-flight `drive_publish` job. PR 1 and PR 2 do not
duplicate PR #2051's `SlotWaitResolver` types inside `aidash-domain::goal`. At
re-evaluation time, the host derives the current upstream resolver from live
upstream state.

To prevent lost wakeups when wait registration races upstream completion, the
existing evaluator sweep must rediscover ready waits even if a notification is
dropped. An unrelated Slot's wait obligation never blocks the judge. The
evidence collector also observes in-flight `drive_publish` jobs instead of
filtering solely to `failed` and `finished` rows
(`server/src/apps/drives/jobs.rs:1128-1155`,
`server/src/apps/execution/repositories/goal_evidence.rs:229-250`).

The six-state evidence decision matrix governs how observations map to logical
decisions, aligned with
[ADR 0161](0161-a-goal-judged-by-a-separate-model-replaces-the-completion-gate.md)
and [ADR 0211](deprecated/0211-evidence-for-a-work-queue-item.md).

| Evidence observation                                                                                                                                                               | Logical decision                                                                                 |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------ |
| A target checkpoint, Pod teardown, or publication is in progress                                                                                                                   | Enter **Evidence Wait**. Consume no `not_yet` round and do not Hold.                             |
| Finalized evidence confirms a correctable missing output, such as `part.md` absent from a finalized checkpoint manifest                                                            | Return `not_yet` per ADR 0211.                                                                   |
| A required input is confirmed absent and cannot be recovered                                                                                                                       | Return `impossible` per ADR 0161.                                                                |
| Permission is revoked, a layer is in `LayerState::Unsaved`, an outcome is `Outcome::Discarded` or `Outcome::Missing`, or verification fails with no active upstream recovery owner | Enter **Judgment Hold**.                                                                         |
| The version of the judged work changed                                                                                                                                             | Discard the stale verdict and re-evaluate. Retain incurred cost and consume no correction round. |
| Evidence becomes temporarily unavailable during post-verdict (`VerdictRecorded`) re-verification, such as Pod teardown starting after the response                                 | Retain the settled receipt and pause in post-verdict **Evidence Wait**.                          |

Do not enter Judgment Hold early while `CheckpointState::Missing` is still
searching alternate copies
(`crates/aidash-domain/src/scratch/lifecycle.rs:678-699`).

Recovery ownership for a Judgment Hold matches the affected aggregate, aligned
with ADR 0211 and ADR 0227.

- A capability or authority problem on a Standalone Task or running Participant
  uses a Run-owned `RunIntervention`, limited to one per Run. The Card Writer
  never updates it directly.
- An unverifiable Work Queue Item uses a Journal-owned Item
  `JudgmentHold(HoldCause)` paired with a Card Writer obligation to notify the
  Conductor. PR 7 extends PR #2049's `ItemWaitResolver::JudgmentHold` to carry
  `HoldCause` and verifies each cause's recovery owner, release condition, and
  notification redelivery.
- A required human decision references a concrete `HumanRequestId`.
- Bare `reason: String` resolvers are prohibited.

### 3. Goal Scope projection

Project `GoalScope::{SingleTask, WorkQueueItem}` from the pinned
`effective_criteria()` and `effective_evidence()` helpers in
`crates/aidash-domain/src/topology/document.rs` (compatible with PR #2077's
fallible typed inputs rather than locked to legacy `Vec<String>`) and from
`QueueItemSpec`'s `instruction` and `inputs` captured when the item starts.
This avoids duplicate persistence and omits a `WorkQueueAggregate` as YAGNI.

The judge request builder takes `&GoalScope` as its single required argument.
For `WorkQueueItem`, the payload carries `item_id`, `item_instruction`,
`assigned_inputs`, and `criteria_origin` (`QueueShared` or `ItemOverride`) as
separate fields. When `criteria_origin` is `QueueShared`, the prompt states the
single-item boundary explicitly so sibling items' deliverables are excluded
(#1504).

### 4. Split fingerprints and `NotYetBudget`

Split verdict validity and progress tracking into two separate types.

- `JudgmentValidityFingerprint` verifies that a recorded verdict still applies
  to the same work. It hashes `goal_revision`, generation, revision,
  Participant Run and attempt, the full evidence set, and submitted content.
- `ProgressEvidenceFingerprint` detects whether work advanced between
  `not_yet` rounds. It hashes target artifact digests, required command
  results, and full content digests for verified reads, publications, and
  attachments. It excludes `judge_generation`, `judge_round`, timestamps,
  arbitrary tool calls, unrelated operation IDs, and repeated identical
  failures.

Keep full `Attachment` content digests in a durable host-owned representation
(or persisted computed fingerprint) and project a separate judge-facing DTO
that omits the digest so digests survive restart for progress comparison
without leaking onto the judge prompt wire
(`crates/aidash-domain/src/goal/evidence.rs`).

`NotYetBudget` follows four rules.

1. Key the budget by `goal_revision`, not by a hash of Goal text, so editing
   the Goal from A to B and back to A stays distinct.
2. Default limits are `(max_stalled_not_yet = 3, max_total_not_yet = 6)` for
   Standalone Tasks and `(3, 3)` for Work Queue Items per ADR 0211. The Work
   Queue path omits unused stalled-count branches.
3. Count the first `not_yet` verdict as `stalled = 1`.
4. When a person answers and resumes work on the same `goal_revision`, reset
   `stalled` to `0`. After `total` reaches its limit, resuming grants at most
   one extra cycle per distinct concrete `HumanRequestId` answer. Replaying
   the same answer grants no extra cycle. Advancing `goal_revision` resets both
   `stalled` and `total`.

Delete the reset on arbitrary tool calls and provider activity at
`crates/aidash-harness/src/agent.rs:3273` (#1507).

### 5. Work-lineage `HandoffRetryBudget`

Per [ADR 0213](deprecated/0213-the-conductor-plans-how-work-moves-between-topologies.md)
(`docs/adr/0213-the-conductor-plans-how-work-moves-between-topologies.md:182`),
retry counts follow the work, inherit on split, and adopt the smallest
remaining allowance on merge. Track remaining handoff retries over a
`WorkLineageId` graph using five rules.

1. Determine lineage from host-recorded and host-verified
   `predecessors: Vec<WorkLineageId>` and successor links.
2. Never infer lineage from free-text `reason` fields or instruction
   similarity.
3. Support splits (one to many, inheriting remaining allowance) and merges (many
   to one, adopting the minimum remaining allowance).
4. Count one business re-request once. Do not consume budget on the internal
   initial `work_handoff` during Task Plan startup
   (`server/src/apps/identity/services/execution/conductor/plan.rs:2294-2306`),
   question answers (`question.is_some()`), resends, infrastructure recovery,
   or duplicate deliveries.
5. Never treat a re-request with unknown lineage as a fresh budget.
   Conservatively inherit the minimum remaining allowance from its predecessor
   or parent lineage.

The default limit is 3. When the budget is exhausted, commit the refusal and
`HumanRequest` creation together as one durable decision that is not rolled
back, and transition reliably into human wait across
`crates/aidash-domain/src/tool/contract.rs` (`Continuation::Wait`),
`aidash-application`, the harness, and the Run FSM (#1509).

### 6. Image capability gate, `goal_propose` validation, and Journal migration

- **Participant Page Image capability gate (#1593).** Reuse
  `BindingSnapshot::model_reads_page_images()`
  (`crates/aidash-domain/src/registry/bindings.rs:1237-1245`), which checks
  for the `image` modality and a current `image/png` media route. Validate the
  resolved model, including Task Model overrides, for every Participant that
  must read images across `topology_check`, `topology_apply`,
  `task_plan_apply`, Playbook application, `queue_enqueue`, dynamic source
  generation, Pending start, Participant replacement or migration, and
  immediately before use. PR 6 adds declaration-time and pre-start validation
  plus existing `RunIntervention` wiring for running Participants. PR 7
  completes Item-level `JudgmentHold(HoldCause)`, authorized replacement,
  preservation of completed Reader evidence, and re-establishment of
  independent reading for a replacement Reviewer.
- **Scoped `goal_propose` pre-approval validation (#1312).** Keep the shared
  fallback in `crates/aidash-application/src/tools/arguments.rs:41-43`
  unchanged. Add version-aware pre-approval semantic validation scoped to
  `goal_propose` for current `playbooks` (version omitted or `latest` allowed)
  and legacy `saved_topology` (nullable legacy schema). Verify on strict
  provider paths that empty references do not create an approval card.
- **Two-stage Journal migration.** Because `Change` and neighboring types in
  `crates/aidash-domain/src/topology/journal.rs` use
  `#[serde(deny_unknown_fields)]`, migrate in two stages while preserving
  historical replay semantics. First ship a reader that accepts both old and
  new event formats. Second enable the new writer only after confirming that no
  old readers remain. Do not guess unprovable legacy state; record explicit
  recovery ownership instead. Reconstruct `GoalScope` provenance from
  `QueueItemRecord.spec` and the pinned `exec.document`. Treat legacy
  Standalone `consecutive_not_yet = n` as the initial lower bound for `total`
  during migration. Keep
  [ADR 0218](deprecated/0218-subnode-journal-owns-stop-and-settle-effects.md)'s 1-minute,
  2-minute, and 4-minute Judge failure retries and fourth-failure Hold (#1706,
  #1715) separate from JSON parse retries, provider outage backoff, database
  settlement retries, and `not_yet` rounds.

## Model test invariants

PR 2 verifies twelve cross-boundary invariants in `aidash-domain` under
ADR 0226 model testing.

1. A crash between provider response and receipt storage causes no automatic
   re-charge and leads to recovery or an explicit Intervention.
2. A crash after settling a first malformed JSON response and before sending
   the second runs the permitted parse retry once. A second malformed response
   ends as a judgment failure. If a prerequisite blocks evidence after
   retry 1 is authorized, the wait and subsequent evidence check retain
   attempt 1. A late `NotStarted` result or attempt 0 receipt cannot
   authorize a send or settle the judgment. Only attempt 1 can progress.
3. A crash after receipt storage and before Journal application retries only
   application of that verdict, with zero repeat Model Calls. On restart or
   re-election, the first evaluation recovers and pins any durable receipt
   before classifying evidence deferrals; transient checkpoint or Runner
   observations must not erase eligibility, consume a round, or trigger a
   second dispatch. Actual version or authority changes invalidate the receipt
   separately.
4. Evidence changes, authority revocation, or cancellation during judgment or
   post-verdict re-verification retains the billed cost, invalidates the stale
   verdict, and consumes no correction round.
5. Pod teardown starting during post-verdict re-verification keeps the settled
   receipt and waits in post-verdict Evidence Wait.
6. Checkpoint completion right before Evidence Wait registration is
   rediscovered by the evaluator sweep, so no wait hangs forever.
7. A finalized checkpoint manifest missing a required file returns `not_yet`
   rather than Judgment Hold. A failed save that is still checking alternate
   copies under `CheckpointState::Missing` does not enter Judgment Hold early.
8. An Item that enters Judgment Hold at `concurrency = 1` releases its slot
   safely and avoids double admission on resume.
9. Duplicate delivery of one verdict counts `not_yet` once. Replaying a human
   answer grants no extra cycle.
10. Editing a Goal from A to B and back to A prevents stale verdict adoption
    across Home, Federation, and completion checks via `goal_revision`.
11. Task Plan replacement, split, merge, and internal startup `work_handoff`
    inherit `HandoffRetryBudget` per ADR 0213 without double counting.
12. Historical Journal replay and mixed-version reads preserve completed
    outcomes and never adopt an unproven verdict.

## Considered options

- **Monolithic FSM owning retries, outages, and interventions.** Rejected.
  Mixing logical transitions with ADR 0233 physical settlement, outage
  scheduling, and concrete aggregate records duplicates state and conflicts
  with single-writer boundaries.
- **Dedicated 120-second Goal Judge wait timer.** Rejected. A timer hides
  whether the upstream prerequisite is still running, can race completion, and
  invents a timeout unrelated to actual recovery ownership.
- **Competing `JudgeVerdictRecorded` Journal event.** Rejected. Persisting a
  second verdict record beside `SubnodeOperationReceipt` and
  `card_judge_requests` creates split-brain recovery states.
- **New `WorkQueueAggregate` persistence layer.** Rejected as YAGNI.
  Projecting `GoalScope` from pinned `effective_criteria()`,
  `effective_evidence()`, and `QueueItemSpec` reuses existing records without a
  second schema.
- **One fingerprint for validity and progress.** Rejected. Validity must detect
  any change affecting safe verdict adoption, while progress must ignore
  rounds, timestamps, arbitrary tool calls, and repeated failures.
- **Keying `HandoffRetryBudget` by `plan_task_id` or Exit Point.** Rejected.
  Reorganizations, splits, and merges move work across tasks and seats, so
  only `WorkLineageId` preserves ADR 0213's work-following semantics.

## Consequences

- `aidash-domain::goal` owns pure judgment logic that can be model-tested
  without a database, runner, or provider.
- Both Work Queue and Standalone adapters share one crash-safe settlement
  contract without double-charging on ambiguous failures.
- Evidence Wait removes false `not_yet` rounds and premature Holds during
  checkpoints, teardowns, and publications while keeping receipt cost intact.
- `JudgmentHold(HoldCause)` and concrete `HumanRequestId` references prevent
  unowned holds and bare-string resolvers.
- The two-stage Journal migration prevents mixed-version deserialization
  failures under `deny_unknown_fields`, at the cost of staging the reader ahead
  of the writer.
- ADR 0218's failure retry schedule and #1706/#1715 guarantees remain intact as
  a separate budget.

## Stacked PR plan

All seven PRs form one linear stack from `develop/0.1.0`. Later PRs forward-integrate
external stack prerequisites when those prerequisites merge.

| Stack | Branch                                                   | Base            | Scope                                                                                                                                                                                                                                                                                                                                                                                                                                                  | External stack prerequisite                                                                                                                                                                                                 |
| ----- | -------------------------------------------------------- | --------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| PR 1  | `docs/issue-2074-goal-judgment-adr`                      | `develop/0.1.0` | Add ADR 0238 (confirm numbering on integration), append cross-references to ADR 0161 and ADR 0211, and update `CONTEXT.md` (`Evidence Wait`, `Judgment Hold`, `Goal Scope`).                                                                                                                                                                                                                                                                           | None                                                                                                                                                                                                                        |
| PR 2  | `feat/issue-2074-goal-judgment-domain-fsm`               | PR 1            | Pure `GoalJudgmentMachine`, `GoalScope`, split fingerprints, `EvidencePrerequisiteRef` (without duplicating PR #2051 types), `NotYetBudget`, `HandoffRetryBudget` (`WorkLineageId`), shared settlement contract (`LogicalJudgmentKey`, 6-state `SettlementObservation`), and 12 cross-boundary model tests.                                                                                                                                            | None                                                                                                                                                                                                                        |
| PR 3  | `fix/issue-1312-goal-propose-pre-approval-validation`    | PR 2            | Scoped version-aware pre-approval semantic validation for `goal_propose` (`playbooks` and legacy `saved_topology`) with strict provider regression tests, leaving `tools/arguments.rs` shared fallback unchanged.                                                                                                                                                                                                                                      | None                                                                                                                                                                                                                        |
| PR 4  | `feat/issue-2074-standalone-goal-judge-settlement`       | PR 3            | Migrate Standalone judgments onto `GoalJudgmentMachine`, durable replay key and pre-inference check, `goal_revision` across Home (`goals.rs`), Federation (`commands.rs`, `runtime.rs`), and completion, `NotYetBudget`, and deletion of `agent.rs:3273` reset (#1507).                                                                                                                                                                                | #1934 Run FSM, #2017 Run resolver, #2015 `OutsideTx`                                                                                                                                                                        |
| PR 5  | `feat/issue-2074-conductor-handoff-retry-budget`         | PR 4            | Conductor `HandoffRetryBudget` (ADR 0213 lineage, split and merge, no double count of internal `work_handoff`) plus atomic refusal and `HumanRequest` across `tool/contract.rs` (`Continuation::Wait`), `aidash-application`, harness, and Run FSM (#1509).                                                                                                                                                                                            | #1934, #2017, #2014 tool receipt contract                                                                                                                                                                                   |
| PR 6  | `feat/issue-1593-participant-page-image-capability-gate` | PR 5            | `BindingSnapshot::model_reads_page_images()` validation across every declaration, start, dynamic generation, replacement, migration, and pre-use path, plus Run Intervention wiring for running Participants (#1593).                                                                                                                                                                                                                                  | PR #2077 (#2014 PR 3)                                                                                                                                                                                                       |
| PR 7  | `feat/issue-2074-work-queue-goal-judgment-integration`   | PR 6            | Two-stage Journal migration, ADR 0233 (`SubnodeOperationReceipt` and `card_judge_requests`) integration, Evidence Wait and post-verdict wait (#2065), in-flight `drive_publish` observation, `JudgmentHold(HoldCause)` ownership and #1593 Item Hold, recovery, readmission, and independent reading re-establishment, `GoalScope::WorkQueueItem` payload (#1504), #1563 resolution, `ItemWaitResolver` wiring, and `scripts/static_checks.py` checks. | #2016 implementation milestones (durable dispatch fence, atomic receipt+request publication, consuming Card Writer; beyond PR 0.5 #2078), #2017 (#2049, #2051), #1934 PR 4, #2014 (#2077), #2015, #2073 regression baseline |
