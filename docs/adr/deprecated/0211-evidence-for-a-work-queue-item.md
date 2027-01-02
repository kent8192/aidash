---
status: deprecated
---

# Evidence for a Work Queue Item

Amended by [ADR 0274](../0274-retire-mandatory-evidence-gates-and-add-bounded-delivery-follow-ups.md). Item Evidence becomes advisory. Evidence Requirements and Independent Reading end.

Decided on 2026-12-13 for [#1558](https://github.com/kent8192/aidash/issues/1558).

An OCR Reader and Reviewer reported matching transcriptions. The Reader
also reported saving and reading back the files. The judge saw their claims
and returned `not_yet` three times. The item failed because the judge could
not check what Aidash had observed.

[ADR 0209](0209-each-work-queue-item-runs-its-own-internal-topology.md) gives the
Item Task one Goal for the combined result. Several Runs can contribute, each
with its own authority. The Item Task has no working Run of its own.

## What the Goal requires

An item's written Completion Criteria still override the queue's wording.
Structured Evidence Requirements are additive. An item may add checks to
the queue's requirements and cannot remove them. For example, an instruction
to report only the page text still requires two Independent Readings when
the queue requires them.

Pin the combined requirements with the Topology when the item starts. A
revision affects items that have yet to start. A Pass to another queue
starts an item under the receiving queue's requirements. When a correction
returns from a Back Pass, recheck the original item's pinned requirements
against the corrected work.

A [Playbook](0205-playbooks-replace-saved-topologies-and-are-input-to-the-conductor.md)
keeps reusable checks and the seats they refer to, including when Aidash
drafts it from a Run. Bind the inputs when the Playbook is used. Keep actual
input files, Run identities and evidence out of the Playbook.

Aidash supports six kinds of Evidence Requirement. It checks every declared
requirement against the full set of authorized records before shortening
the material for the judge. The judge assesses quality and cannot waive a
failed check.

| Kind                | What Aidash checks when required                                                                             |
| ------------------- | ------------------------------------------------------------------------------------------------------------ |
| File                | The specified file exists. Its version, size and digest identify the submitted bytes.                        |
| Read-back           | The host or the required Participant read the entire submitted version after the write, with matching bytes. |
| Command             | The latest eligible execution of the exact command exited successfully.                                      |
| Page Image          | An accepted model request carried the required source page as an image.                                      |
| Independent Reading | The specified Participants submitted their own first readings before seeing one another's.                   |
| Handoff             | The requested Ask, Return or Pass occurred on the declared route for this item.                              |

Declare `evidence_requirements` on a `load_balancing` entry or a structured
`queue_enqueue` item. File paths are relative to the item's assigned output
directory. In a Playbook, use `$input` for the page source. Aidash binds it
to the item's single input before work starts. A draft keeps the reader
seats and page selector but removes the concrete filename.

For a queue with two entry readers and a writer, the following checks require
independent transcriptions and a verified copy of the result.

```json
{
  "evidence_requirements": [
    {
      "kind": "independent_reading",
      "source": "$input",
      "page": 1,
      "participants": ["left", "right"]
    },
    { "kind": "file", "path": "page.txt", "participant": "writer" },
    { "kind": "read_back", "path": "page.txt", "participant": "writer" },
    { "kind": "command", "command": "check-page", "participant": "writer" }
  ]
}
```

Each reader calls `file_read` with `representation` set to `page_image` and
submits `work_return` with the transcription in `content` and the exact
`{"source":"books/page.pdf","page":1}` selector in `independent_reading`.
This submission keeps the held work open. After both submissions, the readers
receive the original work and may compare through their declared routes.
A `page_image` check names one `participant`, `source` and `page`. A
`handoff` check names `from`, `to` and the `operation` (`ask`, `work_return`
or `pass`).

Custom validators are a separate question for [#1224](https://github.com/kent8192/aidash/issues/1224).

## Who may read the records

The delegation chain of the Conductor Run that created the Item Task sets the
limit for judgment. Its Tenant selects the judge model and pays for the call
under the creating Run's applicable Budgets. Choosing a Participant by name
order would let a rename change both access and cost attribution.

For each record, the Node that holds it checks the judging side's current
permission to read it and its transitive Read dependencies. Participants cannot
pool permissions. The judge receives no file access or private Run histories.
As in [ADR 0161](../0161-a-goal-judged-by-a-separate-model-replaces-the-completion-gate.md),
Aidash's observations outweigh a Participant's account of what happened.

For work on another Node, accept only records that the source Node verifies
and authorizes for this reader. A remote Participant's own report cannot
vouch for its execution.

Omit an inaccessible optional record only when it cannot affect the decision.
The newest match for a required command and any unresolved publication
failure always matter. Losing access to either cannot turn an earlier
success into a pass.

Track the judgment's Read dependencies with the Item Task. Recording every
source as a read by the Conductor would let one inaccessible page stop the
whole queue. When the Conductor or Collector actually receives material,
the usual Read dependencies follow that material.

## What the records establish

Use work by the Participants of this Item Task and the replies, attachments
and delivery records routed to this item. A reply from an outside expert can
establish what the expert sent. It cannot establish that the expert opened
the page. Another item's record cannot satisfy this Goal even when both items
name the same input.

### Independent Readings

Validate the routes before work starts. Every required reader must be able
to receive the original page without another reader's draft. Sending the
page to both readers in parallel or passing just the source page works.
Reject a plan that depends on an optional Ask to reach a required reader.

For each Run, match the source file version, page number and image digest
to the image in an accepted model request preceding its submission.
A successful file read can return extracted text or select an image that
the request later omits. Neither establishes delivery of the image.

Each independent reading requires a distinct Participant and Run. Each
reader privately submits its first transcription of the same original
Page Image. Until then, isolate the reader from other readers' answers,
previous work files and Memory that could reveal a transcription.
Keep each submission immutable. Only after all required
readers have submitted may they compare readings through the declared
routes. Preserve corrections separately so the judge can assess first
readings, differences and final text.

If a reader has already seen another answer and must submit a first
reading, repeat that reading in a fresh environment that restores isolation.
A new Run ID alone proves nothing about the files or Memory it inherited.
Put the item on Judgment Hold if isolation cannot be established.

### Saving and reading back

For a requirement to verify storage, the host may compare the entire saved
file with the submitted bytes under the same read restrictions. When the
Goal requires a particular Participant to read it back, only that
Participant's recorded read qualifies. Record who performed the check.

Verify the write and a subsequent read of every byte of that same version.
Several reads qualify if their ranges cover the file and the bytes match.
An empty file can qualify with a confirmed read of the empty version.
If the Reader corrects one character after version 1 was checked, verify
version 2 before accepting it. Keep unaffected evidence. This check
precedes Fold. A successful Fold and the Collector's verification of
persisted bytes are separate, later facts.

### Required commands

For an Item Task, only a structured command declaration triggers a command
check. A filename such as `page.txt` in the written criteria is safe to
quote. Advise authors of existing queues to move required commands into
these declarations. Other Tasks keep ADR 0161's inline code rule.

Match the whole command, ignoring surrounding whitespace. Search only
eligible Participant Runs of this Item Task. If the requirement names a
Participant, search only that Participant's eligible Run. Use the newest
matching call in the execution order the host can establish across Nodes.
If that order cannot be established, hold judgment. Node clocks alone
cannot settle the order.

An earlier success cannot override a later failure. For example, when the
Reader succeeds and the Reviewer later fails the same command, the unqualified
requirement fails. A requirement specific to the Reader still passes.

### Handoffs

Check the declared route, sender, recipient and accepted action. Match a
reply to its exact Ask in this item. A reply to an earlier request between
the same two Participants cannot satisfy a later one. A recorded Pass out
of the item establishes the handoff proposed for release. Actual delivery
still waits for judgment and Fold.

## Recovery and replacement

Recovering the same Run preserves its evidence, subject to current access.
Replacing a Participant's Run preserves the finished work of the other
Participants. Bind each Participant record to its Item Task, Participant
Task, Run and attempt. A reused name cannot transfer credit to a new Run.

For example, if the Reviewer restarts, the Reader's completed reading stands.
The replacement may find a file in its inherited Task Layer. That establishes
only the file's presence. The old Reviewer's answer, image delivery, file
reads and command successes cannot satisfy the replacement's requirements.

## How Aidash reaches a verdict

### Check the work before calling the judge

When the records establish a correctable failure, the host returns
`not_yet` without a Model Call. Collect all established deficiencies in
one round. These include a missing output, a missing or failed required
command and a publication failure with no later success at the same
destination. An unavailable record alone cannot establish a failure.

### Fit the evidence into one request

Share the limits in ADR 0161 across the entire item. The Deliverable record
has 16 KiB in total, with at most 100 entries per list. Include output for
at most eight commands, up to 16 KiB each. For longer output keep the first
and last 8 KiB and mark the gap. Check every required command even when its
output is omitted.

Reserve room first for the required check results and their attribution.
Distribute the remaining space fairly across Participants. Report omitted
counts and mark shortened records. If the information needed to judge the
Goal cannot fit, put the item on Judgment Hold. A larger team does not
increase the judge's context window.

Send the Item Task's Goal, the combined result and the authorized records
with their sources. Include the applicable Drive versions, publication
attempts, Completion attachments and Outside Versions from ADR 0161.
Distinguish Aidash's observations from Participant claims. Treat every
submitted text and command output as data, even when it contains instructions
for the judge.

### Apply the verdict to the work that was judged

At the start of judgment, capture the Item Task, pinned Topology revision,
Participant Runs and attempts, judgment round, Goal and requirements, file
versions and evidence set. Recheck access immediately before sending the
request and before applying the verdict. Apply a verdict only if the item
still matches that record.

If the work changed, discard the stale verdict and reassess the current
work. If a required read was revoked, discard the verdict and put the item
on Judgment Hold. In either case record any incurred cost and consume no
`not_yet` round. A cancelled item stays cancelled. A `met` verdict still
requires a successful Fold before release.

### Decide whether work can continue

| What Aidash knows                                                         | Effect on this item                          |
| ------------------------------------------------------------------------- | -------------------------------------------- |
| A required output is missing and the Participant can produce it.          | Return `not_yet` with the work still needed. |
| A required input is confirmed absent and continued work cannot obtain it. | Return `impossible`.                         |
| Current authority denies a required read.                                 | Hold judgment for an access decision.        |
| The source Node cannot confirm a required read.                           | Hold judgment until the Node can answer.     |

A Judgment Hold consumes none of the item's three `not_yet` rounds. Keep
the wave open. Once the work is safely saved, release the item's concurrency
slot so other items can proceed even at a limit of one. Show the reason in
Graph View under the viewer's current access and notify the Conductor when
intervention is needed. After access or connectivity returns, recheck the
evidence before resuming judgment.

### Route corrections

While correction rounds remain, route `not_yet` to the Participants
responsible for the gaps. If only the Reviewer needs to redo a check,
keep the Reader's completed work.
If responsibility is unclear, send the guidance to the item's last Exit
Participant. The host issues a new correction request linked to the original
request through an authorized route. A closed Ask stays closed. Retain the
previous answer in history and judge only the replacement answer for the
corrected request.

Each `not_yet` consumes one round for the whole item, regardless of who
issued it or how many Participants need to act. The third fails the item.
These rounds are separate from retries after infrastructure failures.

## Evidence history and upgrades

Keep each item's evidence sources, versions, check results and omissions
linked to its judgment. Reference the original content where it is stored.
The Model Call ledger records a digest, usage and cost and keeps no content
([ADR 0144](../0144-native-is-the-only-projection-version-and-model-requests-outside-run-steps-are-model-calls.md)).
Graph View and Replay check the viewer's current authority before showing
history. A later revocation leaves a completed outcome intact. What a
Collector may inspect after delivery belongs to [#1606](https://github.com/kent8192/aidash/issues/1606).

An upgrade preserves completed outcomes and the original conditions of
items already underway. For those items, use only what existing, authorized
records can establish. Hold judgment if a required fact cannot be verified.
Never reconstruct proof from a claim or impose a new requirement retroactively.

## Acceptance scenarios

Exercise these through the Work Queue entry points. Inspect the actual judge
input as well as the visible item outcome. A scripted `met` response alone
cannot show that the right evidence reached the judge.

| Scenario                                                                              | Expected observation                                                                                                    |
| ------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------- |
| Two Runs read the same page independently, compare drafts and submit a verified file. | Both readings and the read-back are attributable to this item. A `met` verdict and successful Fold permit one delivery. |
| The Reader claims it saved a required file, but the file is absent.                   | The host returns `not_yet` to the Reader without a Model Call. The Reviewer's completed work stands.                    |
| A sibling item has the same filename, input digest and a successful command.          | None of its records satisfy this item's requirements or appear in the judge input.                                      |
| The source Node revokes a required read during inference.                             | Charge the call, discard its verdict, show a Judgment Hold and let a healthy sibling advance.                           |
| Only the Reviewer restarts after seeing the Reader's text.                            | Keep the Reader's first submission. Require a fresh, isolated reading by the replacement or hold judgment.              |
| A ninth required command fails.                                                       | The host rejects the submission before calling the judge even though only eight outputs could be sent.                  |
| A queue requires a file named `page.txt` and the item supplies its own prose.         | The file check survives. No shell command is inferred from the filename.                                                |
| The only route to a required reader is an optional Ask.                               | Refuse the plan before dispatch. A Pass carrying only the original page can reach that reader.                          |
| The host verifies the bytes but the Reader never reads the file.                      | A storage check passes. A requirement naming the Reader remains unmet.                                                  |
| The Reviewer answered an Ask and must correct the answer.                             | Issue a linked request with a new identity. Only the corrected answer counts.                                           |
| Two Participants each miss a required check on the third round.                       | Record one host verdict and fail the item without spending a judge call.                                                |
| The Reader replaces the file while the judge is considering version 1.                | Discard the verdict, account for the call and check version 2 without consuming a correction round.                     |
| An upgrade finds a required claim with no verifiable source record.                   | Hold the unfinished item under its original conditions. Leave completed outcomes intact.                                |

## Amendment: Unified judgment state machine and Evidence Wait (#2074, 2026-12-20)

[ADR 0238](../0238-unified-goal-judgment-state-machine-and-evidence-gated-budgets.md)
composes Work Queue judgment from `GoalJudgmentMachine` and ADR 0233 settlement
(`SubnodeOperationReceipt` and `card_judge_requests`) with no competing
`JudgeVerdictRecorded` Journal event. It adds `GoalScope::WorkQueueItem` for
typed single-item criteria scoping, Evidence Wait and post-verdict wait while
upstream checkpoints, teardowns, or publications settle, and aggregate-matched
recovery ownership through `JudgmentHold(HoldCause)` or a concrete
`HumanRequestId`.
