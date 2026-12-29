# Verify Workspace transaction boundaries

Use two Workspaces, two Runs on one Task, and a disposable external
service that records dispatches. Record operation IDs and receipts
without storing credentials. Run the [database checks](database.md)
first. Never hold a database lock across a model call, external request,
or human wait.

## Work Claims

1. Have both Runs announce independent research. Neither announcement
   should block the other. Then race two acquisitions for the same Task,
   resource kind, key, and input version. Expect one holder.
2. Renew after publishing a distinct intermediate Artifact. Replay the
   same progress. The replay and a heartbeat must leave expiry unchanged.
3. Renew with fresh progress and restart the Worker. Check the original
   five-minute lease intervals and the hard limit of 30 minutes from the
   initial grant. The limit survives restart.
4. Let the claim expire with cleanup stopped. A waiting peer takes priority
   over the former holder. Reject any late renewal or result from that
   holder. Check the holder, claim generation, expiry, and execution
   generation in the result transaction.
5. Continue from the last published input version and completed range.
   Verify the new Run cannot mount the previous Run's Scratch.

## External Operations

Race two notifications for one Duty event. Lose the reply after dispatch
and restart the Worker. [Reconcile the operation](egress.md#reconcile-an-unknown-outcome).
Require one dispatch, one receipt history, and one settlement. Repeat
with conflicting arguments and check that both Runs find the same record.
A distinct explicit request for identical arguments requires its own
record and consent.

## Candidate replacement and judgment

Submit the same answer and exact Artifact versions twice. Expect one
pending judgment. Have the submitter race two replacements for the same
candidate ID and Goal revision. Exactly one succeeds. The stale edit
returns the current candidate. A peer's submission waits.

Change the Goal with the Requester's consent. Verify that both pending
and queued candidates for the previous revision become ineligible.
A late verdict cannot complete the Task. The discarded attempt still
counts toward the cap. At the cap, let an active judgment finish. If more
judgment is necessary, release the Slot and ask the Requester.

In a separate Task, publish a later draft without replacing the
submission. Acceptance must adopt the submitted versions exactly once.
Confirm that only the independent Goal Judge can complete the Task.

## Collections and Scripts

Use a standalone Script to create a Record. Race two updates with the
same `expected_version`. Replay the accepted request. Expect one new
version and a conflict for the stale writer. Attempt the same access
from the other Workspace and check that no data crosses the boundary.

See [ADR 0283](../adr/0283-work-claims-have-bounded-ownership.md) and
[ADR 0285](../adr/0285-publish-selected-results-and-judge-the-submitted-versions.md).
Read the earlier test record with
`git show 2f19e3c4eea:docs/operations/transaction-acceptance.md`.
