---
status: superseded by ADR 0288
---

# Extend Cards with outcome summaries, Completion Review, and non-destructive serial Fold Verification

Amends [ADR 0173](0173-a-thread-is-one-request-with-one-root-task-a-life-and-a-card.md), [ADR 0180](0180-each-task-writes-to-its-own-task-layer-and-folds-on-completion.md), [ADR 0182](../0182-drive-publication-checks-what-was-read-and-merges-by-file-kind.md), [ADR 0209](0209-each-work-queue-item-runs-its-own-internal-topology.md), and [ADR 0253](../0253-task-settlement-typed-failures-and-deliverable-lineage.md).

Parallel Tasks and Work Queue Items can each satisfy their own Goal and still conflict semantically when combined: two code changes can break a caller across separate files without a managed Drive read dependency, and two document, OCR, or spreadsheet Tasks can introduce inconsistent terminology or totals. Once Goal judgment passed, Aidash also Folded or published immediately without offering a pre-landing human review step, while human-facing facts about file changes, judge independence, spend, and rollback lived across separate panels rather than on the Card itself.

## Decisions

- **Two-tier outcome summary on existing Cards.** Reuse the Kanban `Card` (`T-123`) rather than introducing a separate decision-card object. On Kanban tiles, expose content-free, viewer-authorized summary badges: changed-file count, Fold status, Goal verdict with distinct-family indicator, flow spend against applicable Budgets for viewers permitted to read that Budget scope, and the active `your_turn` reason. Inside the opened Card header and `DecisionQueue` entries, present a six-part host-verified summary derived strictly from host records: Card and Task revision, Goal or failure premise, Fold and Drive file deltas, evidence and Goal judge verdict, flow spend against Budget, and the rollback target or prior version action.
- **Non-destructive serial Fold Verification across coding and non-coding work.** Support optional serial `Fold Verification` when child Tasks or Work Queue Items Fold into a parent Task Layer and when Tasks Fold into a Named Scratch Space Base that configures verification. Leave the Default Scratch Space unverified by default so unrelated requests on a shared Node space do not serialize one another. A `Fold Verification` policy specifies a command, written `integration_criteria`, or both:
  1. A verification command runs serially on the Runner against an ephemeral candidate union of the current target layer and the Task's `Fold Scope`, with External service secret injection blocked in the same way as Runner `verify`.
  2. When `integration_criteria` is present, the Goal judge evaluates whether the combined target files and candidate Fold delta remain consistent across sections, tables, terminology, or schemas.
  3. If verification fails, the target layer remains unchanged and the Task's `Task Layer` retains every file it produced without discarding deliverables. Aidash routes up to two reconciliation Stints back to the Task or Item with the updated target base and failure details. A third failure keeps all Task Layer files intact and opens an `Intervention` or Work Queue Hold for the Conductor or a person.
- **Opt-in Completion Review with concurrent Space Base recheck.** Allow a Scratch Space default, overridable per Thread or Duty, to require `Completion Review`. When enabled, a Root Task that passes Goal judgment and any configured `Fold Verification` pauses before committing its Fold into the Space Base or publishing to a Drive, moving the Card to `your_turn`. In accordance with [ADR 0076](0076-approval-modes-and-rules-are-a-persons-own-approvals-inside-the-tenants-policy.md) and [ADR 0165](../0165-an-outside-harness-may-answer-approvals-and-questions-in-its-persons-name-with-a-fixed-notice.md), `Completion Review` ignores Auto and Bypass Approval Modes, Approval Rules, Answer Deadlines, and external harness auto-answers.
  - When a person requests changes, the Card returns to `doing` with its un-Folded `Task Layer` intact and delivers the feedback to the Conductor or direct Agent for a follow-up Stint.
  - When a person approves, Aidash commits the Fold and any pending Drive publication immediately if the target `Space Base` has not advanced. If another Card advanced `Space Base` while `Completion Review` waited, Aidash re-runs three-way merge and any configured `Fold Verification` against the new `Space Base` before committing, pausing on conflict or verification failure rather than overwriting newer work.

## Considered Options

- **Introduce a separate Decision Card entity alongside Kanban Cards.** Rejected: a Card already represents one request across `planning`, `your_turn`, `doing`, `stuck`, and `ended`, so a second card concept duplicates human inbox state.
- **Limit Fold Verification to shell test commands.** Rejected: multi-agent OCR, research reports, spreadsheets, and slide decks also require cross-deliverable consistency checks that shell scripts alone cannot express.
- **Discard failed candidate outputs when Fold Verification fails.** Rejected: discarding produced files violates ADR 0180's rule that only an authorized person discards unsaved or un-Folded Task Layer data.

## Consequences

- Human reviewers see verified deltas, judge independence, spend, and rollback targets in one place on the Card without reading raw agent transcripts.
- Concurrent approvals on a shared Named Scratch Space cannot silently overwrite changes Folded while a Card waited in `your_turn`.
