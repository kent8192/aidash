---
status: accepted
---

# Retire mandatory evidence gates and add bounded Delivery Follow-ups

Decided on 2026-12-27 for #2597. This decision also covers #2565 and #2531
and sets the host retry rules for #2598 and #2560.

## Context

In the Skills benchmark, gaps in what Aidash could verify stopped work.

- In #2597, all 146 items in the `reading7` wave had
  `acceptance.require_evidence = true`. The only route was a Pass from
  `read7` to `join7`. No Ask could produce a matching reply, so
  `verified_at_acceptance` could never be true, even after delivery and a read.
- In #2531, four items entered Judgment Hold immediately after read-back
  and Pass. Aidash could not verify a source or the authority to read it.
- In #2565, three items failed after three consecutive `not_yet` verdicts
  each. The Goal judge cited missing source reads or read-backs. Five
  Participant Runs had read 552,864 contiguous UTF-8 bytes without gaps.
  Their `first_readings` were empty because that field records only Page
  Image readings. One item, `p0339-0402`, passed on round 2 after two
  correction rounds.

The Pilot Gate for `p0339-0402` reported `publication_pending` as
`unverifiable` nine times in 15 minutes. It stopped at its absolute
900-second deadline with `unverifiable_deadline_exceeded`.

The host also retried work without an effective limit. In #2598,
`failure_delivery` produced 847 `execution.failure_pending` events across
revisions 1537 through 1761 for the same refusal. In #2560, round 0 of
`card_judge_requests` saw 1,040 lock timeouts. Of 3,316 Subnode Journal
events, 2,957 were `evaluated`. In #1819 and #2188, `apply_patch` retried
an HTTP 409 response 103 times in 41 minutes.

## Decision

1. Evidence informs judgment. Aidash never requires a proof record for
   completion or acceptance.
2. The host enforces authority, Deliverable identity and immutability,
   billing safety, and consistency of external effects.
3. Completed Attempts, Task Settlements, and produced Deliverables are immutable.
4. An authorized downstream recipient can ask the delivering Agent directly
   for missing information or files. A bounded Delivery Follow-up in the
   Thread returns an answer or a new, independent Deliverable.
5. Every automatic retry or follow-up has a durable limit per unit of work,
   an absolute deadline, and a named owner who acts when it stops.

### Downstream acceptance

Retire `load_balancing[].acceptance.require_evidence` and the Ask Evidence
gate. Keep `load_balancing[].acceptance.recipients`. Only the recipient
can choose `accept`, `hold`, or `reject` for its delivery. Count the latest
decision once. A Pass, a read, a genuine Ask reply, or the passage of
time cannot substitute for the recipient's decision.

Ordinary Recipient Decisions are optional. Only an explicit downstream
Goal can require acceptance by named recipients. The sending Item Task
cannot depend on a decision that follows its own completion. Return the
wave manifest when the items reach terminal states.

Apply that distinction wherever `work_queues.rs` calls `acceptance_met()`,
including team completion. An optional decision never blocks the team.
The Conductor owns each required wait. Give it a budget and an absolute
deadline.
If the recipient has ended, rejects the result, or cannot resolve a Delivery
Hold, immediately ask the Conductor to change the plan. Escalate on expiry
as well. The Conductor cannot accept for the recipient. Unrelated work
continues.

### Item Goals and observations

Retire `evidence_requirements` on both queues and items. This removes all
six kinds of checks for `file`, `read_back`, `command`, `page_image`,
`independent_reading`, and `handoff`.
The item's written Completion Criteria apply to its combined result.
Use the queue's criteria when the item omits them.

Retire the Independent Reading isolation protocol and
`work_return.independent_reading`. Use ordinary Topology branches and
joins for parallel independent work. Keep `MediaSourceRef` for typed media
addresses and inputs. Remove its use in Evidence Requirements.

Give the Goal judge and each recipient bounded, non-blocking observations
under their respective read authority. Apply ADR 0221 to each source and
its provenance in `judge/evidence.rs` and on disclosure. Include Drive
publication outcomes, command exit codes, and actual Ask history. For a
pinned Drive text version, report contiguous coverage and gaps in UTF-8
byte ranges without exposing source text. Omit unavailable optional
observations. A missing observation cannot block a call or a decision.

### Mechanical verdicts

Remove the Standalone Task pre-judge `veto()` in `agent/completion.rs`.
Inline code in a Goal no longer declares a Required command. Neither a
missing or failed command nor an unresolved Drive publish failure produces
a host `not_yet`. Collect authorized attachments in `repositories/agent.rs`
independently of `veto()`.

Remove the Work Queue mechanical refusal path from the checks in
`judge/packet.rs` through `Snapshot::refusal` in `judge/evidence.rs` and
every `snapshot.refusal()` call in `judge.rs`.

Keep unresolved publication failures visible to the Agent, judge, and
authorized recipients. Never report a failed publication as successful.
For a Task without a Goal, an unresolved publish failure still fails the
Task through `unresolved_publish()` in `crates/aidash-harness/src/agent.rs`.
An explicit `could_not` still fails without judgment.

### Goal judgment and correction limits

Keep the separate Goal judge. It assesses the result against the Task's
Goal. For an item, it considers only that item's work and assigned inputs.
An observed read proves neither comprehension nor correctness. Missing
records cannot establish that the Agent skipped the work.

Require the judge prompt and the verdict validator to enforce the same
rule. A `not_yet` must name an unmet criterion and an actionable correction.
If the only issue is what the judge cannot observe, stop automatic
corrections. Refer the decision to the Conductor for an item or the
requester for a Standalone Task. Do not synthesize `met`, spend another
round on the same gap, or retry the verdict as a failed judge call.

Keep the ADR 0238 ceilings. The third total `not_yet` fails a Work Queue
Item. A Standalone Task pauses for its requester at three stalled or six
total `not_yet` verdicts. Judge execution failures have their own limit.
A correction cannot clear that count, and a failed call cannot clear the
correction count.

Keep the counters and deadlines across new Attempts and Topology Migrations.
Remove the resets of `judge_not_yet_attempts` in `ItemDispatched` and
`migrate_queue_item` in `journal/queues.rs`. Invalidating a verdict never
refunds earlier rounds. If the Conductor re-enqueues the same work, it
inherits the remaining allowance. Track predecessors explicitly.
Neither a new identifier nor missing lineage grants a fresh allowance.
Keep ADR 0238's explicit Goal revision and human resume rules.

### Operation recovery and Judgment Hold

Retire Evidence Wait as a judge state. The operation's completion or
recovery owner resolves an in-flight `drive_publish`, Pod teardown, or
Task Layer checkpoint (#2065). Until settlement, keep affected outputs
provisional. A missing optional observation cannot turn a pending effect
into final output.

Recheck the judged target and authority before applying a verdict.
Discard a stale verdict if the target changed. Retain the paid verdict
in its durable `SubnodeOperationReceipt` across transient apply failures.
Retry application against the same target without another model call or
charge. If the external outcome is uncertain, reconcile it under ADR 0233
before any further dispatch.

Restrict Judgment Hold to four judge execution safety causes in
`HoldCause`. They are `SettlementAmbiguous`, `SettlementAmbiguousRevoked`,
`ContextOverflow`, and `JudgeFailureLimitReached`. A hold spends no
correction round. The Run owns its Intervention. The Subnode
Journal records an item's hold and the Card Writer notifies the Conductor.
Remove `Decision::Hold(&'static str)` and the `READ_HOLD` grouping in
`judge.rs`, along with the image check in `ItemExecution::hold_cause()`.

| Retired cause          | Responsible action                                                                                                                                                    |
| ---------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `AuthorityRevoked`     | Omit an optional observation without disclosure. For a required input, use ADR 0260's `AuthorityHold` on the affected queue or raise Intervention for the Task owner. |
| `LayerUnsaved`         | The storage or Fold owner recovers the Layer.                                                                                                                         |
| `LayerOutcomeLost`     | If the output is lost, record failure or ask the recovery owner for an explicit decision.                                                                             |
| `MissingRecoveryOwner` | Stop automatic progress and raise Intervention for the Conductor or requester.                                                                                        |
| `CapabilityMismatch`   | Remove the image check used only for proof. Reject an unsupported work capability at admission or fail execution if discovered later.                                 |

### Pilot Gate

Keep the Consumer Receipt in ADR 0253 §4. The Pilot Gate limits bulk
dispatch to prevent a queue from producing empty results at scale
(#1846 and #1849). It cannot decide whether an item's Goal is met or
accept a delivery for anyone.

For a Pilot expected to produce files, verify actual delivery of the
files under the intended consumer's live authority. Check each
file at its destination against its digest. A text-only acceptance cannot
clear that Pilot, even if the result lists no files.

Replace the catch-all `publication_pending` with distinct typed causes
for an undelivered result, publication in progress, an absent consumer,
a pending decision, and a changed destination. Prefer a wake on the
corresponding state change. Preserve the absolute deadline across sample
changes and across the start and end of a Delivery Follow-up.

On expiry, enter Intervention once for that round. Re-evaluation cannot
restart it. Keep the sample repair limit and set a separate, durable
cumulative limit on Conductor `pilot_decide(retry)` rounds for the queue.
A new sample, epoch, or Conductor cannot reset that limit. Once the
Conductor reaches it, a person decides. Record any explicit retry,
waiver, or close under ADR 0253.

## Delivery Follow-up

An authorized downstream recipient can call
`queue_delivery_ask(delivery_ref, question)` for its own Work Queue
Delivery. No reverse `ask` declaration in the Topology is needed.
The request stays on the same Node. Return `cross_node_unsupported`
for cross-Node or Federated requests until capability, authorization on
both Nodes, billing, cancellation, and reconciliation have defined contracts.

### Address and producer

Record the delivering Exit Participant, Task, Run, Attempt, and Agent
Binding on every new `Delivery`. Resolve a legacy delivery only if its
recorded provenance uniquely identifies the delivering Exit and binding.
Otherwise return `producer_unidentifiable`. Never infer the producer from
prose, a seat name, or its current occupant.

| Identifier         | What it names                                                                                                                                                                         |
| ------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `AttemptId`        | One execution attempt. The original Item Attempt identifies the result lineage. A follow-up has its own Attempt.                                                                      |
| `DeliverableId`    | One immutable result. An added or amended file gets a new identity.                                                                                                                   |
| `delivery_ref`     | The particular delivery of a result to one recipient. It grants no authority.                                                                                                         |
| `decision_version` | The decision count returned by `Delivery::version()` in `delivery.rs`. The existing `delivery_version` in `pilot.rs` sums those counts for the item. Neither identifies file content. |
| `request_id`       | One keyed question and its reply. Retries of the same Run operation return the same address.                                                                                          |

Check the caller's authority before revealing whether a target exists.
Reject an unexecutable request immediately with a typed error such as
`authority_revoked`, `participant_replaced`, `subnode_ended`,
`producer_unidentifiable`, or `cross_node_unsupported`. Never substitute
another Agent or enqueue the item again.

### Admission, execution, and reply

In one transaction, the Card Writer checks live authority, the producer
binding, capacity, and the remaining budget. It admits the keyed request,
debits one round, and records the durable wake obligation atomically.
Keep the request outside the completed item's `open_requests`.

After commit, wake the same Agent in a new, short-lived Task and Attempt.
Give that Run the question, the original Deliverable, and only the relevant
history it can still read. Admit each Run Input under ADR 0221. Never copy
the earlier Run's inputs wholesale. Do not revive a closed Participant
Task, a settled Task Layer, a stopped Subnode, or a finished Card.

Use normal Agent Run execution, billing, and recovery. The follow-up
needs no judge scheduler. Run model calls and file I/O outside database
transactions. Recheck authority and request state before committing a reply
and before disclosure.

Use ADR 0239's Run-scoped operation key and journaled `request_id`.
Apply ADR 0240's delivery, wait, and cancellation rules. Recording a reply,
delivering it as a Run Input, and the recipient observing it are separate
events. An unrelated wake cannot satisfy the wait. Close the request on
cancellation, origin end, revocation, or expiry. Never disclose a reply
after closure. Recheck live authority on every redelivery.

### Answers, amended files, and Taint

Send a clarification or text answer only to the asking recipient. Return
each added or amended file as a new, independent Deliverable through the
follow-up Task's own Layer, a Thread Attachment, or a new Drive version.
Link it to the original Deliverable. Never overwrite or Fold back into the
original Item Output Folder. Keep the original Task Settlement unchanged.
Do not run the Goal judge on the reply or transfer the original Attempt's
`met` verdict to new files.

If X and Y received A and Y asks for A', X can keep consuming A.
Notify affected, authorized recipients that A' is available. Each decides
independently whether to use it. Do not replace their deliveries or revoke
historical `Accepted` decisions. Replay and Lineage retain which result
each recipient saw, accepted, and used.

A question alone creates no Deliverable Taint. Report a suspected defect
as a Taint Dispute. Confirmed Deliverable Taint still affects ordinary
consumers under ADR 0253 §3.

Distinguish a read for correction from reliance on A as a valid input.
Record the corrective link from A' to the exact A and the defect under
repair. The link preserves provenance without propagating that taint
to A' merely because the Agent inspected A. A' can be clean when the
Agent replaces the defective material using authorized, untainted inputs.
Reusing affected content remains ordinary consumption. Keep all other
taints and the original taint on A. Any exception for actual reuse still
requires a scoped Taint Waiver.

## Limits on automatic work

### Follow-up budget

Share one durable budget across the original Item Attempt's entire result
lineage. All recipients, deliveries, and amended Deliverables draw from
it. The host enforces these limits together.

| Scope                                     | Limit                                                                        |
| ----------------------------------------- | ---------------------------------------------------------------------------- |
| Original Item Attempt and all its results | Two round-trips total. Debit only on executable admission.                   |
| Same lineage                              | 900 seconds (15 minutes) from first admission, including every wait.         |
| Work Queue                                | Two concurrent follow-ups in a pool separate from item dispatch concurrency. |
| Source Deliverable                        | One concurrent follow-up, even across different recipients.                  |
| Follow-up Task                            | No nested `queue_delivery_ask`.                                              |

Persist charges and the absolute deadline across restarts and revisions.
A retry with the same operation ID returns the recorded outcome without
a second debit or wake obligation. Existing Work Queue and Root Budgets
still bound cumulative spend and calls. After two admissions, refuse new
requests. At the deadline, close outstanding requests. Refer unresolved
needs to the Conductor for a plan change.

Refusals for unexecutable requests spend no rounds. Remember the target
and failure cause. Reject repeats until a relevant precondition changes,
even if the caller supplies fresh operation IDs. Notify the Conductor at
most once per cause for that target while it persists. An unauthorized
caller learns nothing about the target's existence.

Include the requester, producer, request, and resource waits in the
Card's `WaitGraph`. Deny a wait that would close a cycle. Save the
waiting Run's Layer and conversation and release safe resources under
ADR 0209 so the producer can use the only Pod. If a live process prevents
release and no owner can make progress, identify the holder and raise
Intervention for the Conductor. Never take a second item slot to answer.

### Host retries

Persist the attempt ceiling, count, absolute deadline, and escalation
owner with the work itself before retrying. Examples include delivery
of one failed Attempt to Home (#2598), reservation of one judge round
(#2560), and reconciliation of one patch operation (#2188). Worker handoff,
lease reacquisition, restart, redelivery, and evaluator sweeps inherit
the remaining allowance and the original deadline.

Compare only preconditions that can resolve the refusal, such as the
Attempt, Home terminal state, owner or generation, and cancellation.
Never treat a raw `revision` change as progress. Retries, leases,
diagnostics, and `evaluated` events can all advance it.

| Outcome                     | Host action                                                                  |
| --------------------------- | ---------------------------------------------------------------------------- |
| Already applied             | Reconcile with authoritative state and finish once.                          |
| Stale generation            | Mark the obsolete operation and finish without applying it to the successor. |
| Permanent refusal           | Stop immediately and record Intervention.                                    |
| External dependency pending | Wake on a relevant change within the absolute deadline.                      |
| Transient database fault    | Retry within both the durable count limit and the absolute deadline.         |
| Unknown external effect     | Reconcile or raise Intervention. Never resend blindly.                       |

On either limit, stop and record Intervention once for the owning
operation. The Conductor handles team or plan changes. The requester or
operator handles work that requires human action. Preserve the original
failure, warnings, and outstanding obligations. Reconcile slot ownership
before release. Never fabricate success or free a contested slot.

## Migration and Replay

Record the rule change and its effective sequence in the Subnode Journal.
Replay applies the rules in effect at the selected sequence. Keep historical
pins, observations, verdicts, and decisions intact. From the cutover onward,
apply the new rules to existing work without rewriting its pinned Topology.

Reject retired fields on new admission, even on routes with a reachable
Ask. Identify the offending field and location. Direct the Conductor to
keep named recipients for required acceptance, express the intended result
in written criteria, and use branches and joins for parallel work. Update
the guidance in `system/conductor.rs` accordingly.

In `outbox.rs`, separate `waiting_for_evidence` from the obligation to
recover an undelivered result. Remove only proof waits. Retain pending
notices and obligations to recover lost messages, destinations, and files
until delivery or an explicit terminal resolution.

| State at cutover                                                 | Action                                                                                                                                                                                                                                                                                 |
| ---------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1. New Topology, Playbook, or `queue_enqueue` admission          | Reject `require_evidence` and `evidence_requirements` with migration guidance before dispatch. A Pass-only route is valid without those fields.                                                                                                                                        |
| 2. Pending item                                                  | Keep its wave, identity, inputs, and place in the queue. Dispatch under the new rules without re-enqueue.                                                                                                                                                                              |
| 3. Running item                                                  | Keep the current Attempt, pin, work, and counters. Stop enforcing proof requirements. Honor outstanding operations and any isolation below.                                                                                                                                            |
| 4. Proof-only Judgment Hold                                      | Reclassify the cause. Resume judgment on the same work without charging a correction. Route actual authority, storage, or execution problems to their owners.                                                                                                                          |
| 5. Stored paid verdict                                           | Reuse the receipt if the target and authority remain valid. Otherwise discard the stale verdict and preserve billing history. Retry only the apply step for a valid receipt.                                                                                                           |
| 6. Independent Reading in isolation, including `AwaitingRelease` | Keep isolation until an explicit authorized release. Recheck deferred inputs and recipients, deliver authorized inputs and notices once, and record release before lifting isolation. On revocation keep the held delivery in `AuthorityHold`. Never infer `AllReleased` from cutover. |
| 7. Completed item with an `Accepted` delivery                    | Preserve the Settlement, delivery, and decision. Count the acceptance without requiring or inventing Ask proof.                                                                                                                                                                        |
| 8. Completed item with an undecided delivery                     | Keep it undecided. Preserve holds and rejections too. Only a required downstream decision creates a bounded wait.                                                                                                                                                                      |
| 9. Already failed item                                           | Keep its Task Settlement and failure history. Cutover grants no retry and cannot convert failure to success.                                                                                                                                                                           |
| 10. Pilot Intervention                                           | Preserve the sample history, original deadline, retry usage, and open Intervention. Require an explicit decision.                                                                                                                                                                      |

For `reading7`, apply the cutover to all 146 assignments in place.
The instruction in #2597 was "do not waive acceptance." Only the Ask
proof mandate ends. Count only explicit acceptances. Never invent an Ask,
a reply, or `verified_at_acceptance`.

Graph View and Replay show the original and amended Deliverables,
decisions, follow-ups, and Interventions at the selected time. Apply
current access and erasure rules even to historical content.

## Amended decisions

| Decision                                                                                                  | Amendment                                                                                                                                |
| --------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| [ADR 0161](0161-a-goal-judged-by-a-separate-model-replaces-the-completion-gate.md)                        | Keep the Goal judge and remove mechanical command and publish vetoes.                                                                    |
| [ADR 0209](deprecated/0209-each-work-queue-item-runs-its-own-internal-topology.md)                        | Use written criteria and ordinary branches. A post-delivery question runs outside the item.                                              |
| [ADR 0211](deprecated/0211-evidence-for-a-work-queue-item.md)                                             | Retire Evidence Requirements and Independent Reading. Keep Item Evidence advisory.                                                       |
| [ADR 0212](0212-verifying-an-answered-ask-after-delivery.md)                                              | Retire mandatory Ask Evidence. Keep independent Recipient Decisions and bound required waits.                                            |
| [ADR 0232](deprecated/0232-typed-media-source-ref-for-work-queue-evidence.md)                             | Retain typed media inputs without proof declarations.                                                                                    |
| [ADR 0238](0238-unified-goal-judgment-state-machine-and-evidence-gated-budgets.md)                        | Retire Evidence Wait, narrow Judgment Hold, and carry retry counts with the work.                                                        |
| [ADR 0239](0239-unified-keyed-asks.md)                                                                    | Extend keyed requests to Delivery Follow-ups.                                                                                            |
| [ADR 0240](deprecated/0240-conductor-requests-typed-continuations-and-wait-permits.md)                    | Apply delivery, cancellation, and wait rules to those requests.                                                                          |
| [ADR 0253](0253-task-settlement-typed-failures-and-deliverable-lineage.md)                                | Record producer provenance and corrective links. Bound Pilot retries and verify file delivery.                                           |
| [ADR 0260](deprecated/0260-applied-topology-carries-confirmed-plan-inputs-and-queued-revocations-hold.md) | End isolation for new work and require authorized release of existing isolated inputs.                                                   |
| [ADR 0273](0273-goal-judges-share-context-and-investigate-evidence.md)                                    | Retire binding Evidence Requirements, Evidence Wait, and proof-only Judgment Holds while keeping shared context and judge investigation. |

## Preserved invariants

- [ADR 0180](deprecated/0180-each-task-writes-to-its-own-task-layer-and-folds-on-completion.md) gives each Task its own Task Layer and Fold scope.
  [ADR 0194](deprecated/0194-a-restarted-participant-continues-in-its-old-task-layer.md) keeps a restarted Participant in its existing Layer.
  A Delivery Follow-up starts a different Task.
- [ADR 0221](0221-a-run-reads-only-its-run-inputs-and-the-recheck-follows-them.md) limits each Run to authorized Run Inputs and follows
  their provenance on Read Recheck.
- [ADR 0222](deprecated/0222-a-card-s-team-state-has-one-writer.md) keeps one Card Writer.
  [ADR 0224](0224-the-server-never-calls-a-model-or-embedding-provider-while-a-database-transaction-is-open.md) keeps model calls outside transactions.
- [ADR 0231](0231-every-suspended-run-and-wait-carries-a-typed-resolver.md) requires a typed resolver for every wait.
  [ADR 0233](deprecated/0233-work-queue-judgments-settle-through-card-writer-and-leased-settlement.md) separates lease ownership from authority to repeat
  an external effect and preserves paid receipts.
- [ADR 0244](deprecated/0244-a-work-queue-item-writes-to-its-item-output-folder-and-a-failing-queue-holds.md) keeps the Item Output Folder, Fold, and Breaker Hold.

## Considered options

- Reject Pass-only routes or add a synthetic Ask after delivery. Rejection
  prevents valid work and cannot repair a pinned wave. A synthetic Ask
  misrepresents the exchange.
- Revive the settled item, Fold again into its Item Output Folder, and
  advance every recipient's version. That changes the result under a
  consumer that already relied on it.
- Retire the Pilot Gate. Bulk dispatch could repeat an empty delivery
  before a consumer sees the first sample.
- Drop all observations. The judge and recipients would lose reports
  of publication failures and read coverage.
- Drop the Goal judge. The working Agent would assess its own result
  without an independent check against the Goal.
- Give each delivery a follow-up budget. Each recipient and amendment
  could multiply the allowance.
- Compare raw revisions to detect progress. A refusal can advance the
  revision on every retry and keep itself eligible forever.

## Consequences

A recipient can ask for a missing file without reopening completed work.
Consumers can now rely on different Deliverables from the same lineage,
so reports must distinguish delivery, acceptance, and actual consumption.
The shared allowance can run out before every recipient asks a question.
The Conductor must then change the plan or seek a human decision.

Existing Playbooks that declare proof fields need edits before reuse.
A judge can still find a concrete defect in work with complete read
coverage. When the available information cannot settle the question,
a person or the Conductor may need to decide earlier.

## Mandatory acceptance scenarios

1. The pinned `reading7` wave continues with all 146 items on the Pass-only
   route. No item is enqueued twice. Only recipients' actual decisions
   change acceptance counts.
2. With missing read or read-back records, the judge assesses the
   Deliverable against the Goal. A concrete defect gets an actionable
   correction. An observation gap alone triggers neither success nor a loop.
3. Race a Drive publish and Pod teardown with judgment, then fail the
   transaction that applies a paid verdict. Pending output stays provisional,
   a changed target invalidates the verdict, and recovery never bills twice.
4. X accepts and consumes A. Y requests A' and receives a new Deliverable.
   X retains A and its decision. Only Y can read the clarification.
5. Concurrent requests from several recipients serialize on each source
   Deliverable. Across A and A', at most two rounds run in total.
   Retrying an operation spends no extra round. A third request cannot start.
6. Revoke authority, cancel the request, or expire the deadline while the
   producer works. In each case the late reply and its files stay undisclosed.
7. Restart a worker, change leases and revisions, sweep, and redeliver
   the same refusal. Neither the count nor the deadline resets. The host
   reconciles or stops with the failure and obligations intact.
8. With one Pod and item concurrency one, a waiting consumer releases
   safe resources. The follow-up completes or the Conductor receives
   an Intervention that names the blocking resource.
9. Expire a Pilot deadline during a follow-up. Further wakes and the
   reply cannot restart the round or duplicate the Intervention.
   Conductor retries stop at the cumulative limit.
10. In Graph View and Replay, inspect frames before and after cutover
    and correction. Each shows the applicable rules, Deliverables,
    decisions, follow-ups, and Interventions under the viewer's current access.
