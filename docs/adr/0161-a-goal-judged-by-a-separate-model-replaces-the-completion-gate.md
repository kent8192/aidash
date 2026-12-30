# 0161. A Goal judged by a separate model replaces the Completion Gate

- Status: Accepted
- Date: 2026-11-26
- Issues: #698, #1019, #1021, #1023

Amended by [ADR 0274](0274-retire-mandatory-evidence-gates-and-add-bounded-delivery-follow-ups.md). The Goal judge considers command and publication results without a mechanical veto.

Amended by [the 2026-12-30 amendment to ADR 0143](0143-the-only-brakes-on-agents-are-authority-consent-budgets-and-peoples-approvals.md#amendment-2026-12-30). A Goal judge's calls are recorded as spending, and no money Budget limits or stops them.

## Context

The Completion Gate runs deterministic Checks against a registered Working Area.
That works for mechanical checks, but Aidash Tasks also produce proposals,
research and replies whose completion depends on what the requester asks for.
The Working Area and the Artifact copy of the final answer are being removed.

## Decision

A Task may have one Goal of up to 4,000 characters. The requester, the Duty
procedure or the Agent that creates the child Task supplies it. Editing a Duty
procedure only changes the Goals of future Tasks.

When the working model stops with an answer and all waits have settled, Aidash
makes a separate, tool-free Model Call with the Goal and the compacted
transcript. The executing Tenant selects and pays for the judge. An unset or
removed judge model falls back to the working model in a fresh call. The call
and its usage are recorded under `goal_judge` and count against the Task's
applicable Budgets.

A `met` verdict completes the Task. A `not_yet` verdict supplies guidance for
another turn. Three consecutive such verdicts without intervening tool use
pause for the requester. An `impossible` verdict ends the Task as failed and
includes its reason in the Completion Message. The requester may revise the
Goal and resume with the same context. Unparseable responses count as failed
calls. A retry that also fails pauses for the requester. Budget exhaustion
uses the existing wait behavior.

A Task without a Goal completes on the working model's final answer. In either
case the completion is one Thread message per execution attempt. It carries
the final answer, any terminal verdict and the references in the Deliverable.
Events identify that message by ID. Federation carries the Goal to the executor
and the Completion Message back to the requesting side.

## Consequences

Task detail exposes the Goal edits and verdict history with model, time and
reported cost. The judge has only transcript evidence. A Goal can tell the
working Agent what evidence to obtain and present in its transcript.

## Amendment: Agent outcomes and system evidence (#1190, 2026-12-02)

An Agent can declare `done` or `could_not` with `task_outcome`. It can change
its declaration until it stops. A `could_not` declaration requires a reason
of up to 2,000 characters and fails the Task without a judge call. The
Completion Message includes the reason. The requester can rewrite the Goal
and resume the same execution, including a failed Task that had no Goal.
Questions about decisions or permissions use the existing human wait.
Harness errors, limits and Budget stops still apply. An absent declaration
allows normal completion only after the Harness's checks succeed.

Aidash gives the judge the published Drive paths with byte counts, versions
and 12-character digest prefixes, failed publishes with their destinations,
codes and messages of up to 300 characters, Completion attachment names and
byte counts, and Outside Versions. Each list holds up to 100 entries, newest
first. The whole record fits in 16 KiB and counts omitted entries. A Goal names
required commands in inline code spans. Run each named command in its own shell
call with the full command written in the Goal. Aidash uses the newest shell call
whose entire command matches the span, ignoring surrounding whitespace. It
presents up to eight commands with exit codes and verbatim output. If output exceeds 16 KiB, Aidash keeps 8 KiB from each end
and marks the cut. These facts take precedence over claims in the transcript.

A publish failure without a later success at the same destination, a required
command that never ran, and a nonzero result from the newest matching command
each produce a system `not_yet` verdict before Aidash spends a judge call.
These verdicts count toward the existing three-in-a-row pause. For Tasks
without Goals, an unresolved publish failure fails the Task. The judge treats
a confirmed missing required resource as impossible. Conflicting instructions
in the request alone do not make a Goal impossible.

The Goal limit is 10% of the configured judge model's context window using
Aidash's token estimate. The working model supplies the window when there is
no judge. If neither model is known while an open Task is written, the check
runs when an Agent is admitted. If the judge changes and an existing Goal
no longer fits, the Task pauses through the judge-failure path. Completion
attachment limits protect stored bytes and attachment records. The defaults
are 256 files and 4 GiB per Completion Message. Deployment Administrators can
set the Deployment defaults and Tenant overrides through the capacity limit
settings. Scratch Space command slots retain their existing limits.

## Amendment for Work Queue Items (#1558, 2026-12-13)

[ADR 0211](deprecated/0211-evidence-for-a-work-queue-item.md) gives an Item Task explicit
command requirements and a combined record from its Participants. The third
`not_yet` fails the item. A Judgment Hold uses no round. Other Tasks keep
the inline code rule, transcript and pause behavior described above.

## Amendment: Unified judgment state machine and budgets (#2074, 2026-12-20)

[ADR 0238](0238-unified-goal-judgment-state-machine-and-evidence-gated-budgets.md)
moves Standalone and Work Queue judgment transitions onto one pure
`GoalJudgmentMachine`, adds durable replay keys and `goal_revision` checks
across Home and Federation, replaces the arbitrary tool-call reset of
`consecutive_not_yet` with `ProgressEvidenceFingerprint` and `NotYetBudget`,
and introduces Evidence Wait before Judgment Hold while keeping ADR 0161's
`impossible` rule for confirmed irrecoverable missing inputs.
