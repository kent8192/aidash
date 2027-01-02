---
status: deprecated
---

# 0195. A waiting Conductor wakes only for changes to its Tasks, and a member that returns its work ends its Task

Amended in #1902 (2026-12-18): Work Queue progress also counts the completed, failed and cancelled items, so `done` no longer hides how the items ended.

Amended in #2813 (2026-12-29): the turn-end rule also covers a root team, as #1439 decision 8 says. While such a team runs or stops, a turn end becomes a team wait, and a Conductor that still waits when the team settles gets one team notice.

Decided on 2026-12-09 in the #1418 grilling (decisions 2 to 5 and 8). Builds on [ADR 0177](0177-tasks-choose-their-own-topologies-and-declare-dependencies.md) and [ADR 0193](0193-work-queues-separate-dynamic-parallelism-from-topology-and-agents.md). Amended by [ADR 0240](0240-conductor-requests-typed-continuations-and-wait-permits.md): a waiting Conductor also wakes on `conductor_ask` (with durable wake delivery committed atomically when any Conductor Request opens), and cannot commit a team wait or normal Card completion while any Conductor Request remains open; every wait entry is verified at commit time against progress owners and external resolvers.

On the OCR verification rig (runs 7 and 8) a Conductor that waited for its team was woken 5 to 11 times a minute by `handoff` and `run_transition` activations, with nothing new to read. Each wake ended in a status sentence, the Harness judged the Goal `NotYet` and started the next turn at once, and the Conductor could not tell how much time had passed. After three minutes it decided that a Work Queue Task was stuck, stopped it and planned a replacement for work that was still running. It did this four times for one step. In run 8 the opposite fault appeared: a Card finished through `work_return`, but the Conductor's wait never woke, because the member's Task stayed RUNNING in a one-hour team wait while the plan read the Task Finished.

## Decisions

- **A turn that ends while Tasks run does not reach the Goal judge.** When the Conductor ends a turn without a tool call while any Task Plan Task is Running or Stopping, Aidash puts it into a team wait on those Tasks. The Goal judge runs only when none is Running or Stopping.
- **What wakes a waiting Conductor.** A Task Plan Task changing to Finished, Failed or Stopped; a member's `ask` or `topology_request`; human input; Duty events. Member steps and single Work Queue item results do not wake it. A Work Queue item Task is never in the wait set. A Task that is only a Work Queue has no member Task to wait on, so when its last item settles and it reads Finished, Aidash delivers one team notice ("Task X finished.") to the Conductor.
- **A wake without news is not a new activation.** The first `wake_at` stays, and only an event that can end the wait schedules the Run. The rig's `handoff` rows turned out to be the recovery sweep claiming a Run whose turns kept running, not a separate wake source, so they stop with the turn loop and need no change of their own.
- **A member that returns its work ends its Task, once the team has settled.** A team on a Thread directly (a root team) has no plan Task: the same step runs when its Conductor completes, so no returned member stays RUNNING in a one-hour team wait after the Conductor ended (#1439). `work_return` without `continue_work` keeps the member in its team wait while its team still has outstanding work, because work travels along the ask and pass ledger and the member may be asked again. When the team settles, which is the moment its plan Task would read Finished, Aidash completes (COMPLETED, through the normal completion path, so the Fold runs) every member Task that is parked after `work_return`, and ends their Runs. The member whose own `work_return` settles the team is not cancelled under its tool call: it gets no team wait and ends through its own turn. A Finished Task therefore never has a RUNNING member Task, and the Conductor's wait sees COMPLETED events. Follow-up work from the Conductor goes out as a new Task. The same step runs when the last Work Queue item settles.
- **Only not-started Tasks left.** A Ready Task whose dependencies are still running is a reason to wait. A Ready Task whose dependencies are met but that has not started stops the Goal judge, and Aidash tells the Conductor once ("Tasks not started: X, Y") so the turn continues.
- **Time travels with each wake.** Wake results and `task_plan_read` carry the current time and, per Task, the time since it started, the time since its last change and Work Queue progress (done, running, left). `team_stop` lists the running work it discards.

## Considered options

- **Run the Goal judge on every turn end and tune it.** This keeps paying a model call for each quiet wake, and the judge sees no more than the Conductor did.
- **Wake the Conductor on every member step.** This is the behaviour that produced the repeated wakes. The Conductor cannot act on a step and reads silence as a stall.
- **Always complete the member on `work_return`.** A member can be asked again along the ledger. Completing it early would leave the ask without a receiver, or turn each follow-up into a new Task for the same seat.
- **Guard against replacing a running Task.** The Conductor owns the plan. It gets the facts (times, progress, what a stop discards) instead of a refusal.

## Consequences

- A quiet team costs the Conductor no model calls until something it can act on happens, or the one-hour ceiling passes. A ceiling wake says `reason: ceiling` and carries the times.
- A plan entry stores `started_at` and `last_change_at`. Plans stored before this change decode with both empty.
- A member Task that carries a Goal cannot be completed by Aidash. It keeps its state and the Harness completes it with the Goal's verdict as before.
