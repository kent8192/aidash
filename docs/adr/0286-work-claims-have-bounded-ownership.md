---
status: accepted
---

# Work Claims have bounded ownership

Agents can explore the same problem independently. A Work Claim on the
Board tells peers what a Run intends to do. For open-ended work, overlapping
announcements are allowed. Agents can compare findings or negotiate scope.

Only work with a stable identity can be exclusive. For example, two Runs
can research better OCR methods, but only one can hold the claim for page
123 of the same input version in the same Task at a time. A label written
in chat alone cannot reserve a resource.

## Time and ownership

- Grant an exclusive claim for five minutes initially. Record the initial
  grant time, holder, generation and expiration using the authoritative
  clock. The Board shows the current state alongside the announcement.
- A renewal needs new progress on this work. A heartbeat, a repeated
  notification or elapsed compute time alone cannot extend the claim.
  The continuous holding period ends at most 30 minutes after the initial
  grant, including all renewals. A restart cannot reset that clock.
- Completion, retirement and cancellation release ownership. An expired
  claim is available on the next acquisition even if no cleanup job ran.
  Give a waiting peer priority over the previous holder. A client may
  never extend an expired grant.
- Use short transactions for acquisition, renewal, release and accepting
  a result. Never hold a database lock across model calls, tool execution
  or a human wait. Check the holder, generation and expiration at commit.
  A delayed result cannot replace a successor's work.

These durations are initial settings for evaluation. The upper bound limits
continuous ownership even if renewals arrive on time. It does not guarantee
that a replacement is available or that the database is reachable.

## What advances a claim

The host must be able to verify new progress on the claimed work since
the previous grant or renewal. Examples include a distinct intermediate
Artifact, a new test result, a newly processed input range or an observed
advance in a long command's completed units. Record which progress has
already earned a renewal. Model activity, a repeated result under a new
name and self-reported status alone cannot earn another interval.

## Handing off long work

For work likely to exceed the holding period, divide it into resumable
units. Publish completed units as immutable Artifacts while the claim is
valid. Include the input version and the completed range. A progress
counter can justify a renewal but cannot serve as a handoff. Peers must
be able to continue from the published result without the holder's
Scratch Space. Keep the original deadline even if more work remains.

## Recovery

Ownership is separate from the ability to execute a Run. A Pod can
disappear while a Run is still recoverable. Resume with the same claim
only if it is still valid. Expiration allows reassignment without granting
a new right to send an external operation. Preserve the original operation
record, applicable approvals and any unsettled charge until the outcome has
been reconciled.

## One record for each external action

Before dispatch, atomically reserve a shared operation in the Task.
Identify the intended action by its initiating request or Duty event,
operation, Connection and target within the Task. A Run ID, retry ID
or hash of the payload alone cannot identify that intent. Two Agents
responding to the same event must find the same record. Bind the exact
arguments and consent to it. A conflicting payload requires a decision
before dispatch. An intentional repeat needs a distinct explicit request.
Do not merge unrelated requests merely because they have identical text.

Only the holder of the dispatch right may send. Recheck current access,
approval, execution generation and any applicable claim generation before
sending and before accepting a work result. Revoke the previous execution
generation's Egress access on takeover, including active connections.
Record late receipts and settle actual usage once on the original attempt
even when its holder can no longer commit work.

## When a call may have changed an external service

A new holder must be able to find the original operation even after
retirement or a crash. For a potentially mutating call, the following
rule supersedes automatic replay on uncertainty in ADR 0106. A Run
ending cannot cause Aidash to forget a pending external operation.
Local file recovery in ADR 0258 remains a separate case.

1. Check the durable record and receipts for the original operation.
   If needed and authorized, read the external service to reconcile it.
2. If the effect occurred, record that outcome and settle the original
   charge once. Retry only after confirming the request was never sent
   and rechecking the applicable approval and authority.
3. If uncertainty remains, ask the Requester or Owner how to proceed.
   Bind any answer to that exact operation. A person can stop dependent
   work or supply a verifiable receipt. A human report of non-delivery,
   a timeout, an absent search result or an idempotency declaration
   cannot mark the call unsent or authorize a resend. Keep the outcome
   unknown, the receipt history intact and the operation open until
   reconciled. Only dependent work waits. Unrelated work can continue.

## Checks

1. Kill the holder before renewal. Disable background cleanup. A peer can
   acquire the expired claim and the former holder cannot commit a result.
2. Renew repeatedly with progress. At the original 30-minute boundary the
   grant expires, even after a restart, and a waiting peer wins.
3. Lose a response after an external service accepted a request. A successor
   can work on something else while the original operation is reconciled.
   Verify one effect and one settlement for the original operation.
4. Two Runs investigating the same open question can both post findings.
5. Submit the same progress twice, then advance a command's processed
   input range. Only the new progress can renew the grant.
6. Lose the response and make the external record inconclusive. Report
   non-delivery as a person, change holders and receive a late success
   receipt. Verify one dispatch and one charge while an independent
   contribution completes.
7. Run a 45-minute job. At the 30-minute limit, let a waiting peer take
   over. Verify that it resumes at the first unpublished unit using only
   shared results and never recomputes the published range.
8. Race two Agents sending the same notification for one Duty event.
   Verify one dispatch, including during takeover. A stale Pod cannot
   send or commit. A late receipt still settles once. A separately
   requested repeat with identical text can proceed with fresh consent.
