# Goals and completion

The initial request sets Goal revision 1. A participant can propose a
change. Only the Requester's explicit agreement creates a new revision.
Discussion and clarification leave the current Goal in force.

## Completion Candidates

Any participating Run can submit an answer and exact
[Artifact versions](scratch-spaces.md) against the current Goal revision.
Aidash combines identical submissions. Only one Completion Candidate
undergoes judgment at a time.

While judgment is pending, only the original submitter can replace the
candidate. The replacement must name the current `replaces_candidate_id`
and `goal_revision`. Aidash checks both atomically. A stale edit fails and
returns the current candidate. Another participant's submission waits
without interrupting the active judgment.

A new Goal revision invalidates pending and queued candidates for the old
revision. Publishing a new Artifact alone changes nothing. For example,
if a Run submits version 4 and then publishes version 5, the judge can
still accept version 4. Version 5 remains a draft.

## Independent Goal Judge

The Goal Judge checks the entire Goal against the proposed answer and
submitted versions. It can inspect authorized context, examine test
results, and test the work in isolation. It cannot edit the answer,
publish a replacement, or assign repairs.

| Finding                           | What happens next                                                                                                                                                               |
| --------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| The candidate meets the Goal.     | Aidash rechecks the pending candidate and Goal revision atomically, adopts the submitted versions once, and winds down other Runs.                                              |
| A requirement is unmet.           | The judge posts the unmet condition, affected answer or Artifact, reproduction steps, and a specific correction on the Board. A queued candidate can proceed if still eligible. |
| Essential information is missing. | The judge asks for the missing information or decision and releases the Slot while waiting.                                                                                     |

If the Goal asks you to choose a format, your answer establishes that
preference only. Accepting a partial report cannot satisfy a missing page.
You can revise the Goal explicitly if the requirements change.

The Task starts with a finite judgment attempt limit. Each started attempt
counts, including one whose verdict becomes stale. Transport retries of
the same dispatch reuse the attempt. Recovery preserves both the count
and [charges](budgets.md). At the limit, any active judgment finishes.
If another judgment is needed, the Task releases the Slot and asks the
Requester how to proceed.
