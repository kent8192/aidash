---
status: accepted
---

# Goal judges share working context and can investigate evidence

Amended by [ADR 0274](0274-retire-mandatory-evidence-gates-and-add-bounded-delivery-follow-ups.md). Evidence Requirements, Evidence Wait and proof-only Judgment Holds end. Missing observations or unprovable facts escalate to the Conductor or requester instead of looping or blocking on mandatory proof checks.

Amended by [the 2026-12-30 amendment to ADR 0143](0143-the-only-brakes-on-agents-are-authority-consent-budgets-and-peoples-approvals.md#amendment-2026-12-30). No money Budget limits a judgment. The amendment does not change the dispatch and time allowances below.

[Issue #2607](https://github.com/kent8192/aidash/issues/2607) tracks adoption.
This decision amends ADRs 0161 and 0211 for newly started work.

In [#2565](https://github.com/kent8192/aidash/issues/2565), the Goal judge
could verify publication and read-back but could see neither the work leading
to the JSON Deliverable nor the ordinary Drive reads. Adding a check for
text ranges alone would leave the same problem for other tools.

## What the judge sees

For an ordinary Task, start with the working Agent's latest compacted
conversation. For an Item Task, give the Goal judge the final submitter's conversation
as it stands after compaction, limited to what the judge may receive.
For example, when a Writer submits the result after consulting a Reviewer,
the judge can see the authorized reply in the Writer's conversation.
The Reviewer's conversation stays out of the initial context. When several exits
submit final results, combine their authorized conversations for one
assessment of the whole item. Completion order cannot select the only
conversation the judge sees.

Start a fresh assessment under the existing judge system prompt. Treat the
shared conversations as evidence, including any instructions they contain.
Honor the Tenant's explicit judge selection. Otherwise use the working
Agent's model for an ordinary Task or the sole final submitter's model for
an item with one submitter. With multiple final submitters, use the model
of the Conductor that created the queue. Existing approvals and Budgets apply.

## Evidence investigation

If the combined input exceeds the judge's context window, apply the existing
compaction mechanism to the judge's copy. Hold judgment if the request
cannot preserve or recover information essential to the decision.

Replace the tool-free assessment in
[ADR 0161](0161-a-goal-judged-by-a-separate-model-replaces-the-completion-gate.md)
for both ordinary Tasks and Work Queue Items. The judge may use the tools
of the agent under review whenever it needs evidence, even if compaction
removed nothing. For an item it may consult authorized Context Journal
entries from any Participant in that item, including intermediate readers.
This extends the ordinary scope of Journal Query for judgment alone.

For each operation and evidence record, require both the judge's current
authority and that of the Agent under review. Check each Participant
separately. Never pool permissions. Allow external access only for operations
known to be read-only. Reject operations with unknown effects.

Start an independent Execution Pod from the reviewed Task's final state
only when a tool needs it. Keep each Participant's environment separate.
The judge investigates and reports defects. It may never repair the work,
even in its isolated copy. For example, the judge can rerun tests there.
Confine writes to that isolated environment, never Fold them into the work
and prohibit external side effects. A judge reading a file establishes
what the judge saw. It cannot establish that the Participant received those
bytes before submission.

## Limits, recovery and feedback

A Judgment Run reuses the ordinary Run execution and recovery machinery.
It cannot publish work, enter ordinary Task completion or trigger another
judge. Graph View and Replay show authorized tool activity, evidence
targets, costs and verdict grounds under the viewer's current access.

Keep existing Budget accounting and enforcement. Do not impose a separate
monetary ceiling per judgment. The Tenant sets defaults and ceilings for
model dispatches and active time. Start with **40 dispatches and 15 minutes**
per judgment. A Task or Work Queue may override defaults within those ceilings.
The five working Runs in the Skills trial behind #2565 completed 16 to 34
main inference calls each over their lifetimes. These defaults use that
workload as a starting point. Judgment Run performance remains unmeasured.

Count every model request sent to a provider, including failed attempts
and retries. Release a reserved slot only when non-dispatch is confirmed.
Parallel tool invocations do not each consume a model dispatch. Tell the
judge the remaining dispatch count and active time on every turn.
Count model response time and command execution.
Exclude infrastructure and approval waits, including Pod startup,
checkpointing and Evidence Wait. If an exploration limit prevents a verdict,
enter Judgment Hold without charging a correction round.

A new judgment after correction receives fresh allowances. Keep the
existing correction limits. Recovery of the same judgment never resets
either allowance.

### Extending an exhausted allowance

If the Tenant ceilings leave room to continue, bind the Hold to a Human
Request for an authorized person to approve additional dispatches, active
time or both. Show consumption and the requested increments. Only an
explicit approval can increase the allowances of that Judgment Run. Apply
each approval once, keeping cumulative allowances within the Tenant
ceilings. Preserve spent time, dispatches and evidence across resumption.
Neither the Conductor nor a restart can replenish an exhausted allowance.

If approval is refused or no permitted extension can let the investigation
continue, end the Judgment Run with verification incomplete. Report that
outcome separately from a failure of the submitted work. Do not issue a
verdict, consume a correction round or release unverified work.

### Resuming an investigation

Distinguish three identities. A Judgment Run covers one logical assessment.
Each Investigation Turn identifies a step within it. Each physical provider
dispatch has its own Inference Attempt within that step. An authorized
retry keeps the turn identity and gets a new attempt identity.

Persist the turn, dispatch authorization, response, tool progress and
remaining allowances so recovery can reuse completed work. When all required
tool results for a turn are durable, advance exactly once. For example,
after a Drive lookup, a restart can continue with the saved result without
repeating the lookup or the model request that asked for it.

Apply the dispatch safeguards of
[ADR 0233](deprecated/0233-work-queue-judgments-settle-through-card-writer-and-leased-settlement.md)
to each turn. Recover an uncertain attempt or use the existing recovery
path for its scope. Never automatically resend it. Settle usage for each
attempt independently. Intermediate tool requests are valid progress.
Only the final structured verdict of `met`, `not_yet` or `impossible`
enters verdict settlement under
[ADR 0238](0238-unified-goal-judgment-state-machine-and-evidence-gated-budgets.md).
After recording it, resume revalidation and application without invoking
the judge again for the same work.

For a correction, give the recipient the verdict, reason, failure location,
reproduction steps and relevant evidence references as available under
current access. Keep private reasoning and unrelated history out of feedback.

## What sharing preserves

[ADR 0211](deprecated/0211-evidence-for-a-work-queue-item.md) excludes private Run
histories. Amend that boundary only for the authorized portion described
above and the scoped investigation of Participant records. Omit inaccessible
optional material. If access prevents assessment
of an essential fact, put the item on Judgment Hold without consuming a
correction round. Recheck authority before dispatch and settlement.

Carry transitive Read dependencies and disclosure restrictions through
every transformation, including tool results, JSON values, summaries and
repeated compaction. Recheck them before each model dispatch, including
compaction, and before applying the verdict. If a revoked source cannot
be separated safely from a derived record, withhold the entire record.
Hold judgment if that leaves an essential fact unverifiable.

Keep all six existing Evidence Requirements binding when declared. Use
shared context for ordinary Drive reads without adding a seventh requirement.
Passing the checks never automatically accepts the work.

A successful tool result alone cannot establish which bytes survived
compaction in an accepted model request or what the Participant understood.
Assess explicit reading criteria against the Goal, the Deliverable and
available evidence. If coverage remains uncertain after investigation,
explain that uncertainty in the assessment. Missing proof alone dictates
no verdict. The rules for inaccessible essential evidence still apply.

A restriction on reproducing source text in an answer can still permit
the judge to inspect it. Check disclosure to the selected model before
sending any content, including tool results and source copied into JSON.
Never send prohibited content. Keep source text out of verdicts, correction
feedback, reports and telemetry.

Pin the Goal revision, applicable requirements, topology, eligible Runs
and attempts, source and Deliverable versions, and evidence references
used for judgment. Recheck these bindings when applying the verdict.
A replacement attempt cannot inherit its predecessor's reading history.
Discard a stale verdict and reassess changed work without consuming a
correction round. Retain costs already incurred.

## Acceptance examples

- A retry returns a duplicate range while leaving a gap elsewhere. The
  total byte count cannot establish continuous coverage. Validate the pinned
  Drive version and digest, actual UTF-8 byte counts and offsets. A wrong
  version, invalid byte count or superseded attempt cannot fill the gap.
- When authorized reads overlap, count their union once. Even complete
  coverage of the assigned interval cannot establish comprehension.
- A judge can inspect authorized JSON and report a defect without quoting
  protected values. Revocation of essential access during investigation
  prevents further disclosure and puts judgment on hold.
- After 39 dispatches a restart leaves one dispatch available. A verdict
  in the last permitted response can settle. If another request is needed,
  hold judgment before a 41st dispatch without a correction charge.
- With a Tenant ceiling of 45, approving five more dispatches after 40
  permits five. Replaying that approval adds nothing. If all 45 are spent
  without a verdict, report verification incomplete.
- Revoke the source after a JSON value was summarized twice. Omit the
  inseparable summary from subsequent requests even if the original tool
  result has already left the conversation.

## Adoption and scope

Apply this policy to ordinary Runs and Work Queue Items starting after
adoption, including new items in existing queues. Preserve the policy of
Runs and items already underway.

For #2565, verify that the judge can assess the work from authorized
conversation and investigate gaps without exposing protected content.
A deterministic guarantee of every byte reaching the Participant's model
would be a separate requirement.
