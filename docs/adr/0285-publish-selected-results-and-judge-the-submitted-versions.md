---
status: accepted
---

# Publish selected results and judge the submitted versions

Resuming an interrupted Run and handing work to a new Agent serve different
purposes. A Run needs its unfinished work. A peer needs a result it can
identify and use safely while the author continues working.

## Sharing

Each Run has its own Scratch Space. A Run can explicitly publish selected
work as an immutable Artifact version at any time. Finishing, retiring or
losing a Pod never merges private files into shared work. Another Run can
use a published version even if its author has left. Unpublished edits
may need to be reproduced if the author leaves without sharing them.

Create Scratch Space automatically for the Run. Restore the last verified
checkpoint only when that same Run resumes. Make any gap since the last
checkpoint visible. A new Run never mounts the previous Run's files.
Reclaim the working area on termination. Keep [persistent Plugin
data](0286-connections-and-plugins-use-workspace-access.md) separate.

This supersedes the shared directories and automatic transfer in ADRs
0111, 0162, 0180 and 0194. Keep the distinction between recovering the
[same Run](0284-scale-execution-capacity-independently-of-participation.md)
and starting a replacement.

## Submitting a result

Any participating Agent can submit a Completion Candidate. Identify the
Goal revision, proposed answer and exact Artifact versions. Coalesce
identical submissions. Only a changed Goal or a formal replacement
submission supersedes a pending candidate. Keep those events distinct
from conversation, publication and repeated requests to assess the same
result.

While judgment is pending, only the original submitter can replace
the candidate. Require the exact candidate ID and Goal revision being
replaced. Compare them atomically at submission. Reject a stale edit
and show the current candidate. Other submissions wait without
interrupting judgment. If the Goal changes with the Requester's consent,
invalidate submissions for the previous revision, including queued ones.
After a verdict, consider waiting candidates only while the Task still
needs a result for that Goal.

Set a finite judgment attempt limit per Task before work begins.
Count each started attempt, including one whose verdict is discarded.
Retries of the same dispatch cannot consume another attempt. Preserve
the count and charges across replacements and recovery. At the limit,
let an active judgment finish. If more judgment is needed, release the
Slot and ask the Requester how to proceed.

The independent Goal judge examines that candidate against the whole
Goal. It can inspect authorized context, test results and the submitted
work in isolation. It cannot repair the work, publish a replacement or
assign a correction. Apply the investigation principles of ADRs 0273 and
0274 to the shared Task.

- If the Goal is met, verify that the Task still accepts a verdict for
  this candidate and Goal revision. Adopt the submitted versions once.
- For a defect, post the unmet condition, affected Artifact or answer,
  reproduction steps and a concrete correction on the Board. Agents
  decide who will take it on.
- If investigation cannot resolve a material gap, ask a person for the
  missing information or a decision. A gap alone proves neither success
  nor a defect. Release the Slot while waiting. A human answer can
  revise the Goal explicitly or supply a preference the Goal asked for,
  where it serves as evidence of that choice alone. A person accepting
  an output or certifying it as true never establishes Goal completion
  or satisfies remaining requirements.

## Checks

1. Publish v4 and submit it. Publish v5 as a draft during judgment. The
   judge can still accept v4. The Deliverable names v4 and v5 stays a draft.
2. Repeat with the submitter replacing v4 with v5 or an approved change
   of Goal. A late verdict for v4 under the former submission cannot
   complete the Task. A clarification that leaves the Goal unchanged
   does not invalidate the verdict.
3. Retire a Run with a published result and unpublished edits. A new
   Run sees the published version and cannot read the private edits.
4. Point out a missing page in a report. A peer can act on the page
   number, source version and reproduction steps. If the source itself
   is inaccessible, ask a person instead of repeatedly rewriting the report.
5. Race two edits by the submitter based on v4. Exactly one can replace
   it. Another Agent's submission waits and cannot cancel the verdict.
6. Discard a late verdict after replacement, restart and exhaust the
   attempt limit. Verify the original charge, no extra judgment and
   a visible request for a decision.
7. Have a person accept a partial report while requirements remain unmet.
   Verify that the Task stays incomplete until the independent Goal judge
   confirms the whole Goal or the Requester revises the Goal explicitly.
