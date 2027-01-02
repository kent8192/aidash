---
status: deprecated
---

# Subnode Journal owns Stop, Settle and Finished effects

This amends [ADR 0197](0197-subnode-journal.md) and [ADR 0215](0215-work-queues-can-start-items-in-smaller-groups.md). It resolves the split between Journal state and Task/Run execution across Work Queue stops, settlement, re-admission, judge failures, and waiting askers (#1395, #1396, #1408, #1524, #1557, #1700, #1714, #1715).

## Context

Previously, `State::stop` updated only the folded Journal state without returning effects for Item Tasks, Participant Tasks, or Runs, while `State::finished()` checked only queue-row statuses and ignored live Runs. The host mutated queue items and executions directly and sent diffs through `ItemsAdvanced`, and `close_loaded_queues` skipped stopped queues and cancelled Item Tasks via raw SQL without updating Participant Tasks or emitting `task.updated`. Separately, `task_plan_node_stops` lived outside the Journal, `Taken` rejected mixed batches containing non-fresh Item Tasks (#1714), judge failures cut an entire evaluation pass (#1715), and an asker whose Run completed with an open Ask risked being treated as finished or orphaned (#1557).

## Decision

### 1. `decide` is the sole lifecycle writer and returns `Effect`s

`journal::decide` returns the accepted `State`, `Event`, `Vec<Notice>`, and `Vec<Effect>`:

- `CancelItemTask { task }` and `FailItemTask { task }`
- `CancelParticipantTask { task }`
- `CancelRun { run }`
- `RequestNodeStop { task }`

The server effect applier executes Task and Run effects in the Journal append transaction through `store.transition_item_task_in` (emitting `task.updated`) and `store.control_in`, with no raw SQL status updates.

### 2. `ItemsAdvanced` carries no lifecycle fields

`ItemsAdvanced(Box<ItemProgress>)` uses `QueueProgress` and `ItemExecutionProgress`, carrying only non-lifecycle routing, delivery, evidence, and metadata fields. Queue item status, attempts, `child_task_id`, `ItemExecution.phase`, `ItemExecution.participants`, and judge state are written only by `decide` transitions (`ItemDispatched`, `Taken`, `Readmitted`, `Settled`, `Stopped`, `QueuesClosed`, `JudgmentHold`, `JudgeFailed`, `ItemParticipantBound`, `ItemRunBound`, `ItemTaskEnded`, `ItemParticipantUpdated`, `ItemPhaseChanged`).

### 3. Stop, Settle, Finished, per-attempt records, and `ends_unconfirmed`

- **Stop** is recorded at once: queues close, unstarted items settle as `Cancelled` without starting, and `decide` emits cancellation effects for all non-ended Tasks and live Runs in scope (for `Stop::Orphaned(holder)` under [ADR 0216](../0216-return-held-work-before-failing-a-team.md), excluding the already-ended `holder` Task and its Run).
- **Settle** (`Settled`) ends the item's live Runs by emitting `CancelRun` (and Task failure/cancellation effects as required by the `Outcome` and any circuit-breaker-cancelled siblings).
- **Per-attempt records**: `Queue.attempts` stores one `AttemptRecord` per `(item_id, attempt)` holding `item_task`, `item_task_ended`, `participants`, `runs` (`RunRecord` with live vs terminal `ended_phase`), and judge retry state. `State.member_runs` tracks team member Runs.
- **Unconfirmed ends**: `State.ends_unconfirmed` absorbs `pending_node_stops` and the `task_plan_node_stops` table, holding both unconfirmed remote Node stops and cancelled local Runs awaiting `RunEnded`. A 30-second reconcile worker re-requests unconfirmed stops, appends missing `RunEnded` events from `task_executions`, and records a once-per-entry warning (`EndWarningRecorded`) after 10 minutes. Only Node stops do not wait for it: the 500 ms generation loop sends a new one at once and asks again at the same 30-second interval. That loop reads no team without Node Tasks, because a Card it keeps locked stops the team's Work Queues ([#2685](https://github.com/kent8192/aidash/issues/2685)).
- **Finished**: `State::finished()` holds only when `work` is empty, `pending_nodes` is empty, all queue items are terminal, no Item Task or Participant Task has a live Run, no Participant is waiting for a reply, and `ends_unconfirmed` is empty. Task Plan entries read `State::finished()` and `State::is_stop_settled()` directly from the Journal.

### 4. `RunEnded`, waiting-for-reply (#1557), re-admission (#1714), and judge failures (#1715)

- **Run end**: The transaction that writes a Run's terminal `phase` appends `RunEnded { run, task, phase }` to its Subnode Journal (with 30-second reconcile gap-fill; duplicate deliveries are idempotent). If a Run completes (`RunPhase::Completed`) while its holder has an open Ask, the holder is marked `waiting_for_reply` with no Host Return, no Orphaned Work, and no peer stops; reply delivery binds a new Run and clears `waiting_for_reply`.
- **Re-admission** (amends [ADR 0215](0215-work-queues-can-start-items-in-smaller-groups.md)): `Readmitted { queue, item, attempt, task }` re-admits an existing non-terminal Item Task for the same attempt and charges its concurrency slot without creating a new Task or requiring `all_fresh` across a batch. Once `item_task_ended` is recorded, re-dispatch must start a new attempt and a fresh Item Task.
- **Judge failure**: `JudgeFailed { queue, item, attempt, error }` records a Goal judge failure without aborting sibling items in the pass. Retries wait 1, 2, and 4 minutes; a fourth failure places the item into `JudgmentHold` with the error reason and notifies the Conductor.

## Consequences

- No backfill is required; development and rig databases are recreated with `task_plan_node_stops` removed.
- Static checks enforce that queue item lifecycle columns and Task/Run status transitions for Journal effects occur only through `decide` and the effect applier.
- Bounded stateright model checking and property-based tests verify stop-to-no-live-Run termination, `Finished` invariants, `Settle` Run cancellation, re-admission slot accounting, and judge-failure `JudgmentHold` convergence.
